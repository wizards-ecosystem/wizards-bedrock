use core::fmt;
use core::ops::Deref;
use core::sync::atomic::{AtomicU64, Ordering};

use boot_record::{Ran, Record};
use eevdf::{BASE_WEIGHT, Entity, Load, Pick};
use service_tree::Debt;
use stack_layout::StackLayout;
use wake_state::{Event, State as Wake, Word};
use world_tree::{NodeRef, Path, WorldState};
use wost::arch::current::interrupt::{self, TrapFrame};
use wost::arch::current::paging::{Binding, MapError, TaskSlot};
use wost::arch::current::task::{self, Bound, Claimed, Released, STACK_FRAMES, Task, TaskError};
#[cfg(feature = "vmx-smoke")]
use wost::arch::current::vmx;
use wost::arch::current::{cpu, percpu};
use wost::mm::pool::{self as frames, ArenaFrame, Earmark, FrameKind, Refused};
use wost::mm::slab::{Hold, Refusal, Removal};
pub(crate) use wost::sync::ThreadContext;
use wost::sync::{Leaf, SpinLock};

use crate::arena::Local;
use crate::process::ProcessRef;
use crate::processors::MAX_PROCESSORS;
use crate::queue::CallSlot;
use crate::time::{self, NANOSECONDS_PER_MS};
use crate::timepage::WorldClock;
use crate::wait::WaitQueue;
use crate::world::{self, ThreadPool, World, registry};
use crate::{mem, rank};

mod accounts;
use accounts::{Account, Accounts, Groups};

#[cfg(feature = "selftest")]
mod selftest;
#[cfg(feature = "selftest")]
mod service_trace;

#[cfg(feature = "selftest")]
use selftest::{LIVE, RETIREMENTS};
#[cfg(feature = "selftest")]
pub(crate) use selftest::{
    live, report_cross_cpu_service, retirements, subtree_service_is_independent_of_population,
};

const BOOT_STACK_BYTES: u64 = 32 * 1024;

const GUARD_BYTES: u64 = 4096;

// Below the device window, far above the direct map, so a stack address is never either.
const WINDOW: u64 = 0xffff_fe00_0000_0000;

// Past the boot and processor stacks, which start at `WINDOW`.
const TASK_WINDOW: u64 = WINDOW + (1 << 30);

// In the range mainline uses, and the one tunable EEVDF has.
const SLICE_NS: u64 = 3 * NANOSECONDS_PER_MS;

// The most threads one interrupts-off pass wakes, so no world's thread count sets how long a
// processor ignores its timer.
const BATCH: usize = 16;

pub(crate) fn boot_stack_layout() -> Option<StackLayout> {
    StackLayout::new(WINDOW, BOOT_STACK_BYTES, GUARD_BYTES, 1)
}

pub(crate) const fn task_window() -> u64 {
    TASK_WINDOW
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SpawnError {
    Unavailable,
    Limit,
    Memory(Refused),
    Stack(MapError),
    Task(TaskError),
    Arrangement,
}

impl fmt::Display for SpawnError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Unavailable => formatter.write_str("threads are unavailable"),
            Self::Limit => formatter.write_str("the world's thread limit is reached"),
            Self::Memory(reason) => write!(formatter, "no frames for a thread: {reason}"),
            Self::Stack(reason) => write!(formatter, "no kernel stack: {reason}"),
            Self::Task(reason) => write!(formatter, "{reason}"),
            Self::Arrangement => {
                formatter.write_str("the thread's launch state could not be arranged")
            }
        }
    }
}

impl core::error::Error for SpawnError {}

#[derive(Debug)]
pub(crate) struct SpaceSpawnError {
    pub(crate) reason: SpawnError,
    pub(crate) authority: Released,
}

// A program thread's hold on its process's address space, given back once it is off every
// processor.
#[derive(Debug)]
enum Authority {
    Bound(Bound),
    Released(Released),
}

// Where a thread a program created starts in ring 3: no entry block, its argument in `rdi`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Start {
    pub(crate) entry: u64,
    pub(crate) stack: u64,
    pub(crate) argument: u64,
}

// What a program thread carries for its process: its binding, its start when it is not the
// first, and the status of its own `ThreadExit`.
#[derive(Debug)]
struct Program {
    authority: Option<Authority>,
    start: Option<Start>,
    status: Option<u64>,
}

pub(crate) type Entry = fn(&mut ThreadContext, usize);

// Names a thread by its world and its place in that world's arena.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ThreadRef {
    world: NodeRef,
    thread: Local<Thread>,
}

impl ThreadRef {
    pub(crate) fn tag(self) -> [u64; 2] {
        [
            u64::from(self.world.node) << u32::BITS | u64::from(self.world.generation),
            self.thread.to_bits(),
        ]
    }

    pub(crate) fn from_tag(tag: [u64; 2]) -> Self {
        Self {
            world: NodeRef {
                node: (tag[0] >> u32::BITS) as u32,
                generation: tag[0] as u32,
            },
            thread: Local::from_bits(tag[1]),
        }
    }

    pub(crate) fn id(self) -> u64 {
        self.thread.to_bits()
    }

    pub(crate) const fn world(self) -> NodeRef {
        self.world
    }

    // The record in its own world, already held by the caller.
    pub(crate) fn hold_in(self, world: &World) -> Option<Hold<Thread>> {
        (world.node() == self.world)
            .then(|| world.threads.hold(self.thread))
            .flatten()
    }

    fn hold(self) -> Option<Resolved> {
        let world = registry::hold(self.world)?;
        let thread = world.threads.hold(self.thread)?;
        Some(Resolved {
            at: self,
            thread,
            _world: world,
        })
    }
}

// The thread first, so its borrow ends before the world's. A clone takes no lock, so the run
// queue and sleepers link threads by these and reach them without the registry.
#[derive(Clone)]
struct Resolved {
    at: ThreadRef,
    thread: Hold<Thread>,
    _world: Hold<World>,
}

impl fmt::Debug for Resolved {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.at, formatter)
    }
}

impl Deref for Resolved {
    type Target = Thread;

    fn deref(&self) -> &Thread {
        &self.thread
    }
}

fn resolved(thread: ThreadRef) -> Resolved {
    thread
        .hold()
        .unwrap_or_else(|| panic!("a scheduled thread's record is gone"))
}

// A synchronous call by its caller's thread and the generation of that thread's call cell.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Served {
    caller: ThreadRef,
    generation: u64,
}

impl Served {
    fn delivered(self) -> Option<bool> {
        self.caller.hold()?.call.donation(self.generation)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Donation {
    root: Served,
    handed: Served,
    account: NodeRef,
    depth: u8,
}

const MAX_LOAN_DEPTH: u8 = 16;

impl Donation {
    fn delivered(self) -> Option<bool> {
        if registry::state(self.account) != Some(WorldState::Live) {
            return None;
        }
        let mut loan = self;
        let mut delivered = true;
        loop {
            if loan.depth == 0 || loan.depth > MAX_LOAN_DEPTH {
                return None;
            }
            delivered &= loan.handed.delivered()?;
            if loan.depth == 1 {
                return (loan.handed == loan.root).then_some(delivered);
            }
            let source = loan.handed.caller.hold()?;
            let previous = sched(&source, |sched| sched.charge_to)?;
            if previous.root != loan.root
                || previous.account != loan.account
                || previous.depth != loan.depth - 1
            {
                return None;
            }
            loan = previous;
        }
    }
}

pub(crate) fn may_nest_call() -> bool {
    current().and_then(ThreadRef::hold).is_none_or(|thread| {
        sched(&thread, |sched| sched.charge_to)
            .is_none_or(|loan| loan.depth < MAX_LOAN_DEPTH || loan.delivered().is_none())
    })
}

#[derive(Clone, Copy, Debug)]
struct Wait {
    sequence: u64,
    deadline: Option<u64>,
}

// Each link changes only under the lock of the list it is in: a run queue, a wait list, a run
// queue's sleepers or the reaper's list. A thread's entity is fixed while it is queued.
#[derive(Debug)]
struct Sched {
    entity: Entity,
    started: u64,
    ran_ns: u64,
    lag: i64,
    delegated_ns: u64,
    cpu: usize,
    previous: Option<Resolved>,
    next: Option<Resolved>,
    wait: Option<Wait>,
    wait_previous: Option<ThreadRef>,
    wait_next: Option<ThreadRef>,
    sleeping_on: Option<usize>,
    sleeper_previous: Option<Resolved>,
    sleeper_next: Option<Resolved>,
    reap_next: Option<crate::reaper::Exited>,
    member_previous: Option<Local<Thread>>,
    member_next: Option<Local<Thread>>,
    // The synchronous call handed to this thread and the root of its chain, which pays for its
    // running time while both calls are served.
    charge_to: Option<Donation>,
    lent: Option<Hold<World>>,
    service: Option<Hold<World>>,
    pinned: bool,
}

impl Sched {
    const fn new(cpu: usize) -> Self {
        Self {
            entity: Entity::new(BASE_WEIGHT),
            started: 0,
            ran_ns: 0,
            lag: 0,
            delegated_ns: 0,
            cpu,
            previous: None,
            next: None,
            wait: None,
            wait_previous: None,
            wait_next: None,
            sleeping_on: None,
            sleeper_previous: None,
            sleeper_next: None,
            reap_next: None,
            member_previous: None,
            member_next: None,
            charge_to: None,
            lent: None,
            service: None,
            pinned: false,
        }
    }
}

impl Sched {
    // A receiver may run before the caller parks, or race its wake on another processor.
    fn apply_debit(&mut self) {
        self.entity.charge(core::mem::take(&mut self.delegated_ns));
    }

    fn end_loan(&mut self) {
        self.lent = None;
        self.charge_to = None;
    }

    fn world<'a>(&'a self, home: &'a Hold<World>) -> &'a Hold<World> {
        self.lent.as_ref().or(self.service.as_ref()).unwrap_or(home)
    }
}

// A thread of its world: its record, switch state and kernel stack all lie in that world's arena.
#[derive(Debug)]
pub(crate) struct Thread {
    task: Task,
    name: &'static str,
    entry: Option<(Entry, usize)>,
    owner: Option<ProcessRef>,
    #[cfg(feature = "vmx-smoke")]
    execution: Execution,
    read_sectors: AtomicU64,
    wake: AtomicU64,
    sched: SpinLock<Leaf, Sched>,
    program: SpinLock<Leaf, Program>,
    // The cell of the synchronous call this thread makes, and the wait its outcome ends.
    call: CallSlot,
    called: WaitQueue,
}

#[cfg(feature = "vmx-smoke")]
#[derive(Debug)]
enum Execution {
    Native,
    Virtual(SpinLock<Leaf, Option<vmx::Vcpu>>),
}

impl Thread {
    pub(crate) const fn call(&self) -> &CallSlot {
        &self.call
    }

    pub(crate) fn wake_caller(&self) {
        self.called.wake_all();
    }

    // The calling thread waits here for its call's outcome, handing the processor to `to`.
    pub(crate) fn wait_call(
        &self,
        context: &mut ThreadContext,
        until: Option<u64>,
        ready: impl Fn() -> bool,
        to: Option<Sleeper>,
    ) {
        self.called.wait_handing(context, until, ready, to);
    }
}

fn sched<R>(thread: &Thread, change: impl FnOnce(&mut Sched) -> R) -> R {
    change(&mut thread.sched.lock_leaf())
}

fn sched_of<R>(thread: ThreadRef, change: impl FnOnce(&mut Sched) -> R) -> R {
    sched(&resolved(thread), change)
}

fn advance(thread: &Thread, event: Event) -> Option<Word> {
    let mut word = Word::from_bits(thread.wake.load(Ordering::Acquire));
    loop {
        let next = wake_state::step(word, event)?;
        match thread.wake.compare_exchange(
            word.bits(),
            next.bits(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => return Some(next),
            Err(seen) => word = Word::from_bits(seen),
        }
    }
}

// Succeeds only on the wait `sequence` names, so a stale link never ends a later wait.
fn claim(thread: &Thread, sequence: u64) -> Option<Wake> {
    advance(thread, Event::Claim { sequence }).and_then(Word::state)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Mode {
    // The running thread stays a candidate and counts in the average.
    Preempt,
    // It counts in the average but is not a candidate.
    Yield,
    // It is leaving the processor and counts in nothing.
    Leave,
}

#[derive(Debug)]
struct Ready {
    first: Option<Resolved>,
    last: Option<Resolved>,
    inversions: usize,
    load: Load,
}

impl Ready {
    const EMPTY: Self = Self {
        first: None,
        last: None,
        inversions: 0,
        load: Load::EMPTY,
    };

    fn push(&mut self, thread: &Resolved) {
        self.insert_after(
            thread,
            sched(thread, |sched| sched.entity),
            self.last.clone(),
        );
    }

    // Cross only strictly later deadlines. This preserves FIFO ties even on a disordered list.
    fn requeue(&mut self, thread: &Resolved) {
        let entity = sched(thread, |sched| sched.entity);
        let mut previous = self.last.clone();
        while let Some(at) = &previous {
            let Some(earlier) = sched(at, |sched| {
                entity
                    .deadline_before(&sched.entity)
                    .then(|| sched.previous.clone())
            }) else {
                break;
            };
            previous = earlier;
        }
        self.insert_after(thread, entity, previous);
    }

    fn insert_after(&mut self, thread: &Resolved, entity: Entity, previous: Option<Resolved>) {
        self.load.add(&entity);
        let next = match &previous {
            Some(previous) => sched(previous, |sched| {
                self.inversions += usize::from(entity.deadline_before(&sched.entity));
                sched.next.replace(thread.clone())
            }),
            None => self.first.replace(thread.clone()),
        };
        match &next {
            Some(next) => sched(next, |sched| sched.previous = Some(thread.clone())),
            None => self.last = Some(thread.clone()),
        }
        sched(thread, |sched| {
            sched.previous = previous;
            sched.next = next;
        });
    }

    // A thread on no queue has no previous and is not first, so removing it changes nothing.
    fn remove(&mut self, thread: &Resolved) -> bool {
        let first = self.first.as_ref().map(|first| first.at);
        let Some((previous, next, entity)) = sched(thread, |sched| {
            (sched.previous.is_some() || first == Some(thread.at))
                .then(|| (sched.previous.take(), sched.next.take(), sched.entity))
        }) else {
            return false;
        };
        self.load.remove(&entity);
        let following = match &next {
            Some(next) => Some(sched(next, |sched| {
                sched.previous = previous.clone();
                self.inversions -= usize::from(sched.entity.deadline_before(&entity));
                sched.entity
            })),
            None => {
                self.last = previous.clone();
                None
            }
        };
        match previous {
            Some(previous) => sched(&previous, |sched| {
                self.inversions -= usize::from(entity.deadline_before(&sched.entity));
                if let Some(following) = following {
                    self.inversions += usize::from(following.deadline_before(&sched.entity));
                }
                sched.next = next;
            }),
            None => self.first = next,
        }
        true
    }

    fn choose(&self, mode: Mode, running: Option<&Resolved>) -> Option<Resolved> {
        let entity = running.map(|thread| sched(thread, |sched| sched.entity));
        let average = self.load.average(entity.as_ref())?;
        let current = running.filter(|_| mode == Mode::Preempt);
        let mut pick = Pick::new(average);
        let mut best = None;
        let mut cursor = self.first.clone();
        while let Some(at) = cursor {
            let (better, next) = sched(&at, |sched| {
                let better = pick.offer(&sched.entity);
                if better && self.inversions == 0 {
                    (true, None)
                } else {
                    (better, sched.next.clone())
                }
            });
            if better {
                best = Some(at);
            }
            cursor = next;
        }
        if let Some(current) = current
            && pick.offer(&sched(current, |sched| sched.entity))
        {
            best = Some(current.clone());
        }
        match best {
            Some(thread) => Some(thread),
            // With the running thread excluded, nobody eligible is honest: it keeps the CPU.
            None if mode == Mode::Yield => None,
            // With everyone considered `eevdf` always finds someone; first in line is the backstop.
            None => self.first.clone().or_else(|| current.cloned()),
        }
    }
}

#[derive(Debug)]
struct RunQueue {
    accounts: Accounts,
    ready: usize,
    sleepers: Option<Resolved>,
    last_sleeper: Option<Resolved>,
    current: Option<Resolved>,
    active: Option<Account>,
    revisit: bool,
    idle: Option<Resolved>,
}

impl RunQueue {
    const EMPTY: Self = Self {
        accounts: Accounts::EMPTY,
        ready: 0,
        sleepers: None,
        last_sleeper: None,
        current: None,
        active: None,
        revisit: false,
        idle: None,
    };

    fn is_idle(&self, thread: ThreadRef) -> bool {
        self.idle.as_ref().is_some_and(|idle| idle.at == thread)
    }

    fn account(thread: &Resolved) -> (Account, Path) {
        sched(thread, |sched| {
            let world = sched.world(&thread._world);
            (world.node(), world.scheduler_path())
        })
    }

    fn current_in(&self, account: Account) -> Option<&Resolved> {
        self.current
            .as_ref()
            .filter(|_| self.active == Some(account))
    }

    fn average(&self, account: Account) -> Option<u64> {
        let running = self
            .current_in(account)
            .map(|thread| sched(thread, |sched| sched.entity));
        self.accounts.ready(account).load.average(running.as_ref())
    }

    fn choose(&mut self, mode: Mode) -> Option<Resolved> {
        self.revisit = false;
        for _ in 0..BATCH {
            let next = self.pick(mode)?;
            if !self.expire_queued_loan(&next) {
                #[cfg(feature = "selftest")]
                service_trace::selected(self, &next);
                return Some(next);
            }
        }
        self.revisit = true;
        if mode == Mode::Leave {
            if !time::is_calibrated() {
                while let Some(next) = self.pick(mode) {
                    if !self.expire_queued_loan(&next) {
                        return Some(next);
                    }
                }
            }
            self.idle.clone()
        } else {
            None
        }
    }

    fn expire_queued_loan(&mut self, next: &Resolved) -> bool {
        if self
            .current
            .as_ref()
            .is_some_and(|current| current.at == next.at)
        {
            return false;
        }
        let loan = sched(next, |sched| sched.charge_to);
        if loan.is_none_or(|loan| loan.delivered().is_some()) {
            return false;
        }
        let (account, _) = Self::account(next);
        assert!(self.take_ready(account, next), "an expired loan is queued");
        sched(next, |sched| {
            sched.end_loan();
            sched.lag = 0;
        });
        self.place(next, None);
        true
    }

    fn pick(&mut self, mode: Mode) -> Option<Resolved> {
        let mut account = self.accounts.select();
        if mode == Mode::Yield
            && let Some(active) = account
            && let Some(current) = self.current_in(active)
        {
            if let Some(next) = self.accounts.ready(active).choose(mode, Some(current)) {
                return Some(next);
            }
            let (_, path) = Self::account(current);
            account = self.accounts.select_without(active, &path);
        }
        let Some(account) = account else {
            let current = self.current.as_ref().map(|current| current.at);
            return (mode != Mode::Yield || self.active.is_none())
                .then(|| self.idle.clone().filter(|idle| Some(idle.at) != current))
                .flatten();
        };
        let current = self.current_in(account);
        let mode = if current.is_some() { mode } else { Mode::Leave };
        self.accounts.ready(account).choose(mode, current)
    }

    fn requeue(&mut self, thread: &Resolved) {
        let Some(account) = self.active else {
            panic!("a returning thread has no account");
        };
        self.accounts.ready_mut(account).requeue(thread);
        self.ready += 1;
    }

    fn leave_current(&mut self) {
        if let Some(account) = self.active.take()
            && self.accounts.ready(account).first.is_none()
        {
            self.accounts.deactivate(account);
        }
    }

    fn charge_current(&mut self, thread: &Resolved, now: u64) {
        let (ran, expired) = charge(thread, now);
        if let Some(account) = self.active
            && ran != 0
        {
            let (_, path) = Self::account(thread);
            self.accounts.charge(account, &path, ran);
        }
        if expired {
            sched(thread, Sched::end_loan);
            self.account_current(thread);
        }
    }

    fn account_current(&mut self, thread: &Resolved) {
        if self.is_idle(thread.at) {
            return;
        }
        let (account, path) = Self::account(thread);
        if self.active == Some(account) {
            return;
        }
        self.leave_current();
        let average = self.average(account);
        sched(thread, |sched| {
            sched.entity.place(average.unwrap_or(0), 0, SLICE_NS);
        });
        self.accounts.activate(account, &path);
        self.active = Some(account);
    }

    fn next_event(&self, now: u64) -> Option<u64> {
        let running = self.current.as_ref()?;
        #[cfg(feature = "selftest")]
        service_trace::publish(self);
        if self.revisit {
            return Some(now);
        }
        let runnable = self.ready + usize::from(!self.is_idle(running.at));
        let (remaining, lending) = sched(running, |sched| {
            (sched.entity.remaining_slice(), sched.lent.is_some())
        });
        let slice_end = (runnable > 1 || lending).then(|| now.saturating_add(remaining));
        // Only while a program's thread runs, so an idle kernel still takes no alarm.
        let clock_refresh = running
            .owner
            .is_some()
            .then(|| now.saturating_add(clock_of(running.at.world).refresh_interval_ns()));
        // Every sleeper is due once the clock is revoked.
        let earliest_sleeper = self.sleepers.as_ref().and_then(|first| {
            if time::is_calibrated() {
                sleeper_deadline(first)
            } else {
                Some(now)
            }
        });
        earliest(
            earliest(earliest(slice_end, earliest_sleeper), clock_refresh),
            time::recovery_deadline(now),
        )
    }

    // The slice runs from here, so a decision slower than what is left of it never bills the
    // arriving thread for time it spent waiting to be switched in.
    fn hand_over(&self) -> Option<u64> {
        let now = time::scheduler_now_ns();
        if let Some(running) = &self.current {
            sched(running, |sched| sched.started = now);
        }
        self.next_event(now)
    }

    fn restore_loan(thread: &Resolved) {
        let donation = sched(thread, |sched| {
            sched.charge_to.filter(|_| sched.lent.is_none())
        });
        if let Some(donation) = donation {
            let payer = donation
                .delivered()
                .is_some()
                .then(|| registry::hold(donation.account))
                .flatten();
            sched(thread, |sched| {
                if payer.is_none() {
                    sched.charge_to = None;
                    sched.lag = 0;
                }
                sched.lent = payer;
            });
        }
    }

    // The arriving thread's processor is this one, and it may not yet be off its last one.
    fn place(&mut self, thread: &Resolved, debt: Option<Debt>) {
        Self::restore_loan(thread);
        let (account, path) = Self::account(thread);
        let average = self.average(account);
        sched(thread, |sched| {
            let average = average.unwrap_or(sched.entity.vruntime());
            if sched.delegated_ns != 0 {
                let before = sched.entity.vruntime();
                sched.apply_debit();
                let debit = sched.entity.vruntime().wrapping_sub(before);
                sched.lag = sched
                    .lag
                    .saturating_sub(i64::try_from(debit).unwrap_or(i64::MAX));
            }
            sched.entity.place(average, sched.lag, SLICE_NS);
        });
        self.accounts.ready_mut(account).push(thread);
        self.accounts.activate(account, &path);
        if let Some(debt) = debt {
            self.accounts.merge_debt(debt);
        }
        self.ready += 1;
    }

    // After every sleeper due no later than `deadline`, so equal deadlines wake in order.
    fn sleep(&mut self, cpu: usize, thread: &Resolved, deadline: u64) {
        let mut previous = self.last_sleeper.clone();
        if self
            .sleepers
            .as_ref()
            .and_then(sleeper_deadline)
            .is_some_and(|due| deadline < due)
        {
            previous = None;
        }
        while let Some(at) = &previous {
            if sleeper_deadline(at).is_some_and(|due| due <= deadline) {
                break;
            }
            previous = sched(at, |sched| sched.sleeper_previous.clone());
        }
        let next = match &previous {
            Some(previous) => sched(previous, |sched| sched.sleeper_next.replace(thread.clone())),
            None => self.sleepers.replace(thread.clone()),
        };
        match &next {
            Some(next) => sched(next, |sched| sched.sleeper_previous = Some(thread.clone())),
            None => self.last_sleeper = Some(thread.clone()),
        }
        sched(thread, |sched| {
            sched.sleeper_previous = previous;
            sched.sleeper_next = next;
            sched.sleeping_on = Some(cpu);
        });
    }

    // A revoked clock wakes every sleeper. The alarm brings the next batch at once.
    fn wake_due(&mut self, now: u64) {
        let clock_live = time::is_calibrated();
        for _ in 0..BATCH {
            let Some(first) = self.sleepers.clone() else {
                return;
            };
            if clock_live && sleeper_deadline(&first).is_some_and(|deadline| deadline > now) {
                return;
            }
            let wait = self.detach_sleeper(&first);
            if let Some(wait) = wait
                && claim(&first, wait.sequence) == Some(Wake::Waking)
            {
                self.place(&first, None);
                assert!(
                    advance(&first, Event::Place).is_some(),
                    "a claimed sleeper could not be placed"
                );
            }
        }
    }

    fn detach_sleeper(&mut self, thread: &Resolved) -> Option<Wait> {
        let (previous, next, wait) = sched(thread, |sched| {
            sched.sleeping_on = None;
            (
                sched.sleeper_previous.take(),
                sched.sleeper_next.take(),
                sched.wait,
            )
        });
        match &next {
            Some(next) => sched(next, |sched| sched.sleeper_previous = previous.clone()),
            None => self.last_sleeper = previous.clone(),
        }
        match previous {
            Some(previous) => sched(&previous, |sched| sched.sleeper_next = next),
            None => self.sleepers = next,
        }
        wait
    }

    fn unlink_sleeper(&mut self, cpu: usize, thread: &Resolved) {
        if sched(thread, |sched| sched.sleeping_on) == Some(cpu) {
            self.detach_sleeper(thread);
        }
    }

    fn take_ready(&mut self, account: Account, thread: &Resolved) -> bool {
        if !self.accounts.ready_mut(account).remove(thread) {
            return false;
        }
        self.ready -= 1;
        if self.active != Some(account) && self.accounts.ready(account).first.is_none() {
            self.accounts.deactivate(account);
        }
        true
    }

    // The first ready thread off every processor leaves with thread lag and subtree debt.
    fn take_off_cpu(&mut self, thief: usize) -> Option<(Resolved, Option<Debt>)> {
        let mut account = self.accounts.first();
        while let Some(group) = account {
            let mut cursor = self.accounts.ready(group).first.clone();
            while let Some(at) = cursor {
                if !at.task.is_on_cpu() && can_steal(&at) {
                    let average = self.average(group);
                    assert!(self.take_ready(group, &at), "a stolen thread is queued");
                    let loan = sched(&at, |sched| sched.charge_to);
                    let expired = loan.is_some_and(|loan| loan.delivered().is_none());
                    sched(&at, |sched| {
                        if expired {
                            sched.end_loan();
                            sched.lag = 0;
                        } else {
                            sched.lag =
                                sched.entity.lag(average.unwrap_or(sched.entity.vruntime()));
                        }
                        sched.cpu = thief;
                    });
                    let (account, path) = Self::account(&at);
                    let debt = self.accounts.take_debt(account, &path);
                    return Some((at, debt));
                }
                cursor = sched(&at, |sched| sched.next.clone());
            }
            account = self.accounts.next(group);
        }
        None
    }

    // `next` leaves the queue and is claimed, so no other processor can pick it or free it.
    fn switch_in(&mut self, cpu: usize, next: Resolved, now: u64) -> Claimed {
        self.active = if self.is_idle(next.at) {
            None
        } else {
            let (account, path) = Self::account(&next);
            if self.accounts.ready_mut(account).remove(&next) {
                self.ready -= 1;
            }
            self.accounts.activate(account, &path);
            Some(account)
        };
        sched(&next, |sched| {
            sched.started = now;
            sched.cpu = cpu;
        });
        *NAMES[cpu].lock_leaf() = next.name;
        let bit = 1 << cpu;
        if self.is_idle(next.at) {
            IDLE.fetch_or(bit, Ordering::AcqRel);
        } else {
            IDLE.fetch_and(!bit, Ordering::AcqRel);
            RAN.fetch_or(bit, Ordering::Relaxed);
        }
        let claimed = next.task.claim().unwrap_or_else(|| {
            panic!("thread {} was picked while it is on a processor", next.name)
        });
        self.current = Some(next);
        claimed
    }
}

fn can_steal(thread: &Resolved) -> bool {
    !sched(thread, |sched| sched.pinned)
}

fn sleeper_deadline(thread: &Resolved) -> Option<u64> {
    sched(thread, |sched| sched.wait.and_then(|wait| wait.deadline))
}

// Every switch happens after its guard drops, with interrupts off throughout.
static QUEUES: [SpinLock<rank::RunQueue, RunQueue>; MAX_PROCESSORS] =
    [const { SpinLock::new(RunQueue::EMPTY) }; MAX_PROCESSORS];

// What each processor runs, for a panic report that must not resolve a record.
static NAMES: [SpinLock<Leaf, &'static str>; MAX_PROCESSORS] =
    [const { SpinLock::new("") }; MAX_PROCESSORS];

// Processors whose idle thread runs, those that schedule at all, and those that ran another.
static IDLE: AtomicU64 = AtomicU64::new(0);
static SCHEDULING: AtomicU64 = AtomicU64::new(0);
static RAN: AtomicU64 = AtomicU64::new(0);

fn this_processor() -> usize {
    percpu::processor()
}

// Its last processor if idle, else an idle one, else its last; only processors that schedule.
fn target_for(previous: usize) -> usize {
    let scheduling = SCHEDULING.load(Ordering::Acquire);
    let idle = IDLE.load(Ordering::Acquire);
    wake_state::wake_target(previous as u32, idle & scheduling, scheduling)
        .map_or(previous, |cpu| cpu as usize)
}

// A busy processor may have no alarm armed, so any other target hears of its new thread.
fn notify(target: usize) {
    if target != this_processor() {
        percpu::send_reschedule(target);
    }
}

// The caller holds the thread off both processors and holds neither run queue.
fn take_migration_debt(thread: &Resolved, source: usize, target: usize) -> Option<Debt> {
    if source == target {
        return None;
    }
    RunQueue::restore_loan(thread);
    let (account, path) = RunQueue::account(thread);
    QUEUES[source]
        .lock_ranked()
        .accounts
        .take_debt(account, &path)
}

static REPORTED: AtomicU64 = AtomicU64::new(0);

// What syscalls and switches cannot log, reported by the service worker.
pub(crate) fn reports_pending() -> bool {
    crate::user::reports_pending()
        || RAN.load(Ordering::Acquire) != REPORTED.load(Ordering::Acquire)
}

pub(crate) fn report() {
    crate::user::report();
    report_processors();
}

pub(crate) fn report_processors() {
    let ran = RAN.load(Ordering::Acquire);
    if REPORTED.swap(ran, Ordering::AcqRel) == ran {
        return;
    }
    let processors = ran.count_ones() as usize;
    crate::info!("threads: threads ran on {processors} processors");
    crate::info!("{}", Record::Ran(Ran { processors }));
}

// Apply late debits only to thread lag. The server already paid the world's service once.
fn charge(thread: &Thread, now: u64) -> (u64, bool) {
    let (ran, donor) = sched(thread, |sched| {
        let ran = now.saturating_sub(sched.started);
        sched.apply_debit();
        sched.entity.charge(ran);
        sched.ran_ns = sched.ran_ns.saturating_add(ran);
        sched.started = now;
        if sched.entity.slice_is_spent() {
            sched.entity.renew_deadline(SLICE_NS);
        }
        (ran, sched.charge_to)
    });
    let Some(donation) = donor else {
        return (ran, false);
    };
    let Some(delivered) = donation.delivered() else {
        return (ran, true);
    };
    if delivered && let Some(donor) = donation.root.caller.hold() {
        sched(&donor, |sched| {
            sched.delegated_ns = sched.delegated_ns.saturating_add(ran).min(SLICE_NS);
        });
    }
    (ran, false)
}

#[derive(Debug)]
pub(crate) struct WaitLinks {
    first: Option<ThreadRef>,
    last: Option<ThreadRef>,
}

impl WaitLinks {
    pub(crate) const fn new() -> Self {
        Self {
            first: None,
            last: None,
        }
    }

    fn push(&mut self, thread: ThreadRef) {
        sched_of(thread, |sched| {
            sched.wait_next = None;
            sched.wait_previous = self.last;
        });
        match self.last {
            Some(last) => sched_of(last, |sched| sched.wait_next = Some(thread)),
            None => self.first = Some(thread),
        }
        self.last = Some(thread);
    }

    fn pop(&mut self) -> Option<ThreadRef> {
        let first = self.first?;
        self.unlink(first);
        Some(first)
    }

    fn unlink(&mut self, thread: ThreadRef) {
        let Some((previous, next)) = sched_of(thread, |sched| {
            (sched.wait_previous.is_some() || self.first == Some(thread))
                .then(|| (sched.wait_previous.take(), sched.wait_next.take()))
        }) else {
            return;
        };
        match previous {
            Some(previous) => sched_of(previous, |sched| sched.wait_next = next),
            None => self.first = next,
        }
        match next {
            Some(next) => sched_of(next, |sched| sched.wait_previous = previous),
            None => self.last = previous,
        }
    }
}

pub(crate) type WaitList = SpinLock<rank::Wait, WaitLinks>;

// A world's threads, linked through their records, so its teardown reaches every one.
#[derive(Debug)]
pub(crate) struct Members {
    first: Option<Local<Thread>>,
}

impl Members {
    pub(crate) const EMPTY: Self = Self { first: None };
}

pub(crate) type MemberList = SpinLock<rank::Reap, Members>;

fn member(world: &World, thread: Local<Thread>) -> Hold<Thread> {
    world
        .threads
        .hold(thread)
        .unwrap_or_else(|| panic!("a world's thread list named a record that is gone"))
}

fn join(world: &World, thread: Local<Thread>) {
    let mut members = world.members.lock_ranked();
    let first = members.first.replace(thread);
    sched(&member(world, thread), |sched| {
        sched.member_previous = None;
        sched.member_next = first;
    });
    if let Some(first) = first {
        sched(&member(world, first), |sched| {
            sched.member_previous = Some(thread);
        });
    }
}

// False for a record that is gone or not linked.
fn leave(world: &World, thread: Local<Thread>) -> bool {
    let mut members = world.members.lock_ranked();
    let Some(held) = world.threads.hold(thread) else {
        return false;
    };
    let (previous, next) = sched(&held, |sched| {
        (sched.member_previous.take(), sched.member_next.take())
    });
    if previous.is_none() && members.first != Some(thread) {
        return false;
    }
    match previous {
        Some(previous) => sched(&member(world, previous), |sched| sched.member_next = next),
        None => members.first = next,
    }
    if let Some(next) = next {
        sched(&member(world, next), |sched| {
            sched.member_previous = previous;
        });
    }
    true
}

// Wakes each waiting thread of the world, which retires at its next return to ring 3, and
// answers whether every one of them is released. Interrupts are on between batches.
pub(crate) fn stop_world(node: NodeRef) -> bool {
    stop(node, None)
}

// Wakes each waiting thread of an ending process, which then retires on its way to ring 3.
pub(crate) fn stop_process(process: ProcessRef) {
    stop(process.world(), Some(process));
}

fn stop(node: NodeRef, only: Option<ProcessRef>) -> bool {
    let Some(world) = registry::hold(node) else {
        return true;
    };
    let mut cursor = world.members.lock_ranked().first;
    while let Some(start) = cursor {
        let (next, woken) = stop_batch(&world, (node, only), start);
        if woken {
            reschedule_timer(Some(time::scheduler_now_ns()));
        }
        cursor = next;
    }
    world.threads.is_empty()
}

// A pass whose `start` left the list meanwhile starts again from the head, since a process's stop
// walks only once.
fn stop_batch(
    world: &Hold<World>,
    (node, only): (NodeRef, Option<ProcessRef>),
    start: Local<Thread>,
) -> (Option<Local<Thread>>, bool) {
    let members = world.members.lock_ranked();
    let linked = members.first == Some(start)
        || world
            .threads
            .hold(start)
            .is_some_and(|held| sched(&held, |sched| sched.member_previous.is_some()));
    if !linked {
        return (members.first, false);
    }
    let mut cursor = Some(start);
    let mut woken = false;
    for _ in 0..BATCH {
        let Some(at) = cursor else {
            break;
        };
        let held = Resolved {
            at: ThreadRef {
                world: node,
                thread: at,
            },
            thread: member(world, at),
            _world: world.clone(),
        };
        let (wait, next) = sched(&held, |sched| (sched.wait, sched.member_next));
        if let Some(wait) = wait
            && only.is_none_or(|process| held.owner == Some(process))
        {
            woken |= wake(&held, wait.sequence) == Some(Wake::Waking);
        }
        cursor = next;
    }
    (cursor, woken)
}

pub(crate) fn current() -> Option<ThreadRef> {
    task::current_tag().map(ThreadRef::from_tag)
}

pub(crate) fn current_id() -> u64 {
    current().map_or(0, ThreadRef::id)
}

pub(crate) fn processor_ns() -> u64 {
    current().and_then(ThreadRef::hold).map_or(0, |thread| {
        sched(&thread, |sched| {
            sched
                .ran_ns
                .saturating_add(time::scheduler_now_ns().saturating_sub(sched.started))
        })
    })
}

// One lock at a time. Each processor contributes intervals already closed on that processor.
pub(crate) fn service_ns(node: NodeRef) -> u64 {
    let online = SCHEDULING.load(Ordering::Acquire);
    let mut ns = 0_u64;
    for (index, queue) in QUEUES.iter().enumerate() {
        if online & (1 << index) != 0 {
            ns = ns.saturating_add(queue.lock_ranked().accounts.consumed(node));
        }
    }
    ns
}

pub(crate) fn account_read(sectors: u64) {
    if let Some(thread) = current().and_then(ThreadRef::hold) {
        thread.read_sectors.fetch_add(sectors, Ordering::Relaxed);
    }
}

pub(crate) fn read_sectors() -> u64 {
    current()
        .and_then(ThreadRef::hold)
        .map_or(0, |thread| thread.read_sectors.load(Ordering::Relaxed))
}

pub(crate) fn current_process() -> Option<ProcessRef> {
    current()?.hold()?.owner
}

pub(crate) fn service_payer() -> Option<Hold<World>> {
    let thread = current()?.hold()?;
    let (loan, payer) = sched(&thread, |sched| {
        (sched.charge_to, sched.world(&thread._world).clone())
    });
    if loan.is_some_and(|loan| loan.delivered() != Some(true)) {
        Some(thread._world.clone())
    } else {
        Some(payer)
    }
}

pub(crate) fn is_available() -> bool {
    QUEUES[0].lock_leaf().current.is_some()
}

#[derive(Debug)]
struct Prepared {
    name: &'static str,
    entry: (Entry, usize),
    owner: Option<ProcessRef>,
    start: Option<Start>,
    #[cfg(feature = "vmx-smoke")]
    execution: Execution,
}

const fn program(start: Option<Start>) -> Program {
    Program {
        authority: None,
        start,
        status: None,
    }
}

fn take(earmark: &mut Earmark) -> ArenaFrame {
    earmark
        .take(FrameKind::ArenaObject)
        .unwrap_or_else(|| panic!("a thread outran the frames it earmarked"))
}

#[derive(Debug)]
pub(crate) struct Reservation {
    slot: TaskSlot,
    earmark: Earmark,
    debit: ThreadDebit,
}

#[derive(Debug)]
struct ThreadDebit {
    world: Hold<World>,
    reserved: bool,
}

impl Drop for ThreadDebit {
    fn drop(&mut self) {
        if self.reserved {
            self.world.credit_thread();
        }
    }
}

pub(crate) fn reserve(
    context: &mut ThreadContext,
    world_ref: NodeRef,
) -> Result<Reservation, SpawnError> {
    if !is_available() {
        return Err(SpawnError::Unavailable);
    }
    let world = registry::hold(world_ref).ok_or(SpawnError::Unavailable)?;
    let records = ThreadPool::frames_for(1).ok_or(SpawnError::Memory(Refused::NoMemory))?;
    let wanted = records + 1 + STACK_FRAMES as u32;
    if !world.debit_thread() {
        return Err(SpawnError::Limit);
    }
    let debit = ThreadDebit {
        world,
        reserved: true,
    };
    let earmark =
        frames::earmark(context, debit.world.arena(), wanted).map_err(SpawnError::Memory)?;
    let slot = mem::reserve_task(context).map_err(SpawnError::Stack)?;
    Ok(Reservation {
        slot,
        earmark,
        debit,
    })
}

fn create(
    context: &mut ThreadContext,
    world: NodeRef,
    prepared: Prepared,
) -> Result<ThreadRef, SpawnError> {
    let reservation = reserve(context, world)?;
    create_reserved(context, reservation, prepared)
}

fn create_reserved(
    context: &mut ThreadContext,
    reservation: Reservation,
    prepared: Prepared,
) -> Result<ThreadRef, SpawnError> {
    let Reservation {
        mut debit,
        slot,
        mut earmark,
    } = reservation;
    let record = take(&mut earmark);
    let stack = core::array::from_fn(|_| take(&mut earmark));
    // Before the space lock, which clears the flag: the creator's own flag is wanted.
    let interruptible = interrupt::are_enabled();
    let task = mem::map_task(context, slot, record, stack, start, interruptible)
        .map_err(SpawnError::Stack)?;
    let world = &debit.world;
    let thread = world.threads.insert(&mut earmark, || Thread {
        task,
        name: prepared.name,
        entry: Some(prepared.entry),
        owner: prepared.owner,
        #[cfg(feature = "vmx-smoke")]
        execution: prepared.execution,
        read_sectors: AtomicU64::new(0),
        wake: AtomicU64::new(Word::default().bits()),
        sched: SpinLock::new(Sched::new(this_processor())),
        program: SpinLock::new(program(prepared.start)),
        call: CallSlot::new(),
        called: WaitQueue::new(),
    });
    join(world, thread);
    let thread = ThreadRef {
        world: world.node(),
        thread,
    };
    debit.reserved = false;
    resolved(thread).task.name(thread.tag());
    #[cfg(feature = "selftest")]
    LIVE.fetch_add(1, Ordering::AcqRel);
    Ok(thread)
}

pub(crate) fn prepare_processor(context: &mut ThreadContext, processor: usize) -> bool {
    let Some(groups) = Groups::prepare() else {
        return false;
    };
    QUEUES[processor].lock(context).accounts.install(groups);
    true
}

pub(crate) fn discard_processor(context: &mut ThreadContext, processor: usize) {
    let groups = QUEUES[processor].lock(context).accounts.discard();
    drop(groups);
}

// The boot thread becomes a thread of the root world, so the scheduler can name it.
pub(crate) fn adopt_boot(context: &mut ThreadContext) {
    if !QUEUES[0].lock(context).accounts.prepared() {
        return;
    }
    let Some(root) = world::root() else {
        crate::warn!("threads: no root world; the boot thread runs alone");
        return;
    };
    let Some(task) = Task::boot() else {
        return;
    };
    let Some(world) = registry::hold(root) else {
        panic!("the root world did not resolve");
    };
    let mut earmark = match ThreadPool::earmark(context, world.arena(), 1) {
        Ok(earmark) => earmark,
        Err(reason) => {
            crate::warn!("threads: no record for the boot thread: {reason}; it runs alone");
            return;
        }
    };
    let mut first = Sched::new(0);
    first.entity.place(0, 0, SLICE_NS);
    first.started = time::scheduler_now_ns();
    let thread = world.threads.insert(&mut earmark, || Thread {
        task,
        name: "boot",
        entry: None,
        owner: None,
        #[cfg(feature = "vmx-smoke")]
        execution: Execution::Native,
        read_sectors: AtomicU64::new(0),
        wake: AtomicU64::new(Word::default().bits()),
        sched: SpinLock::new(first),
        program: SpinLock::new(program(None)),
        call: CallSlot::new(),
        called: WaitQueue::new(),
    });
    join(&world, thread);
    drop(world);
    let thread = ThreadRef {
        world: root,
        thread,
    };
    let held = resolved(thread);
    held.task.name(thread.tag());
    *NAMES[0].lock_leaf() = "boot";
    {
        let mut queue = QUEUES[0].lock(context);
        let (account, path) = RunQueue::account(&held);
        queue.accounts.activate(account, &path);
        queue.active = Some(account);
        queue.current = Some(held);
    }
    // Every processor that schedules has an idle thread, so a decision there always finds one.
    if let Err(reason) = make_idle(context, root, 0) {
        panic!("threads: no idle thread for the boot processor: {reason}");
    }
    SCHEDULING.fetch_or(1, Ordering::AcqRel);
    RAN.fetch_or(1, Ordering::Relaxed);
}

fn make_idle(context: &mut ThreadContext, root: NodeRef, cpu: usize) -> Result<(), SpawnError> {
    let prepared = Prepared {
        name: "idle",
        entry: (idle_loop, 0),
        owner: None,
        start: None,
        #[cfg(feature = "vmx-smoke")]
        execution: Execution::Native,
    };
    let idle = resolved(create(context, root, prepared)?);
    if let Err(reason) = idle.task.borrow_roots() {
        panic!("a fresh idle thread refused to borrow roots: {reason}");
    }
    QUEUES[cpu].lock(context).idle = Some(idle);
    Ok(())
}

// One per other online processor, which then leaves its park for its idle thread.
pub(crate) fn start_idle(context: &mut ThreadContext) {
    if !is_available() {
        return;
    }
    let Some(root) = world::root() else {
        return;
    };
    let online = percpu::online_set();
    for cpu in (0..MAX_PROCESSORS).filter(|cpu| online & (1 << cpu) != 0) {
        if QUEUES[cpu].lock(context).idle.is_some() {
            continue;
        }
        match make_idle(context, root, cpu) {
            Ok(()) => notify(cpu),
            Err(reason) => crate::warn!("threads: no idle thread for processor {cpu}: {reason}"),
        }
    }
}

// An online processor's bring-up context, interrupts on, until its idle thread exists.
pub(crate) fn run_processor(cpu: usize) -> ! {
    loop {
        let mut saved = interrupt::disable();
        let claimed = {
            let mut queue = QUEUES[cpu].lock_ranked();
            queue
                .idle
                .clone()
                .map(|idle| queue.switch_in(cpu, idle, time::scheduler_now_ns()))
        };
        if let Some(claimed) = claimed {
            SCHEDULING.fetch_or(1 << cpu, Ordering::AcqRel);
            task::enter(claimed, saved);
        }
        // Enabling and halting are one step, so the reschedule that announces the thread is kept.
        saved.wait_for_interrupt();
        saved.restore();
    }
}

// One run-queue lock at a time, and interrupts off from the take to the place, so this processor
// never runs another thread while the stolen one is on no queue.
fn steal(context: &mut ThreadContext) -> bool {
    let me = this_processor();
    if QUEUES[me].lock(context).ready > 0 {
        return true;
    }
    let scheduling = SCHEDULING.load(Ordering::Acquire);
    let mut ready = [0; MAX_PROCESSORS];
    for (cpu, count) in ready.iter_mut().enumerate() {
        if scheduling & (1 << cpu) != 0 {
            *count = QUEUES[cpu].lock(context).ready as u32;
        }
    }
    while let Some(source) = wake_state::steal_source(&ready, me) {
        let saved = interrupt::disable();
        let taken = QUEUES[source].lock(context).take_off_cpu(me);
        if let Some((thread, debt)) = taken {
            QUEUES[me].lock(context).place(&thread, debt);
            saved.restore();
            return true;
        }
        saved.restore();
        // A pinned or still-running queue cannot rule out another source.
        ready[source] = 0;
    }
    false
}

// It runs only when nothing else can, so it never logs: a thread lock it held could wait forever.
fn idle_loop(context: &mut ThreadContext, _: usize) {
    loop {
        if reports_pending() {
            crate::queue::request_reports();
        }
        if steal(context) {
            yield_now(context);
            continue;
        }
        cpu::halt();
    }
}

pub(crate) fn spawn(
    context: &mut ThreadContext,
    name: &'static str,
    entry: Entry,
    argument: usize,
) -> Result<ThreadRef, SpawnError> {
    spawn_placed(context, name, entry, argument, None)
}

#[cfg(any(
    feature = "net-bench",
    feature = "e1000e-witness",
    feature = "nvme-bench"
))]
pub(crate) fn spawn_on(
    context: &mut ThreadContext,
    name: &'static str,
    entry: Entry,
    argument: usize,
    cpu: usize,
) -> Result<ThreadRef, SpawnError> {
    spawn_placed(context, name, entry, argument, Some(cpu))
}

fn spawn_placed(
    context: &mut ThreadContext,
    name: &'static str,
    entry: Entry,
    argument: usize,
    cpu: Option<usize>,
) -> Result<ThreadRef, SpawnError> {
    let root = world::root().ok_or(SpawnError::Unavailable)?;
    let thread = create(
        context,
        root,
        Prepared {
            name,
            entry: (entry, argument),
            owner: None,
            start: None,
            #[cfg(feature = "vmx-smoke")]
            execution: Execution::Native,
        },
    )?;
    mark_runnable_on(thread, cpu);
    Ok(thread)
}

#[cfg(feature = "vmx-smoke")]
pub(crate) fn spawn_virtual(
    context: &mut ThreadContext,
    name: &'static str,
    entry: Entry,
    vcpu: vmx::Vcpu,
) -> Result<ThreadRef, SpawnError> {
    let root = world::root().ok_or(SpawnError::Unavailable)?;
    let reservation = reserve(context, root)?;
    let thread = create_reserved(
        context,
        reservation,
        Prepared {
            name,
            entry: (entry, 0),
            owner: None,
            start: None,
            execution: Execution::Virtual(SpinLock::new(Some(vcpu))),
        },
    )?;
    Ok(Unstarted(thread).dispatch(Some(this_processor())))
}

#[cfg(feature = "vmx-smoke")]
pub(crate) fn take_virtual_processor() -> vmx::Vcpu {
    let held = current()
        .and_then(ThreadRef::hold)
        .unwrap_or_else(|| panic!("VMX entry has no current thread"));
    let Execution::Virtual(vcpu) = &held.execution else {
        panic!("VMX entry belongs to a native thread");
    };
    vcpu.lock_leaf()
        .take()
        .unwrap_or_else(|| panic!("the virtual processor was already taken"))
}

#[cfg(feature = "vmx-smoke")]
pub(crate) fn has_virtual(world: &World) -> bool {
    let members = world.members.lock_ranked();
    let mut cursor = members.first;
    while let Some(at) = cursor {
        let thread = member(world, at);
        if matches!(&thread.execution, Execution::Virtual(_)) {
            return true;
        }
        cursor = sched(&thread, |sched| sched.member_next);
    }
    false
}

#[cfg(not(feature = "vmx-smoke"))]
pub(crate) const fn has_virtual(_world: &World) -> bool {
    false
}

#[derive(Debug)]
#[must_use = "an unstarted thread retires unless dispatched"]
pub(crate) struct Unstarted(ThreadRef);

impl Unstarted {
    pub(crate) fn dispatch(self, cpu: Option<usize>) -> ThreadRef {
        let thread = self.0;
        core::mem::forget(self);
        mark_runnable_on(thread, cpu);
        thread
    }
}

impl Drop for Unstarted {
    fn drop(&mut self) {
        let saved = interrupt::disable();
        retire_unstarted(self.0);
        crate::reaper::submit(self.0);
        saved.restore();
    }
}

pub(crate) fn spawn_in_space(
    context: &mut ThreadContext,
    name: &'static str,
    entry: Entry,
    binding: Binding,
    (owner, start, cpu): (ProcessRef, Option<Start>, Option<usize>),
    reservation: Option<Reservation>,
    arrange: impl FnOnce(&mut ThreadContext) -> bool,
) -> Result<ThreadRef, SpaceSpawnError> {
    prepare_in_space(
        context,
        name,
        entry,
        binding,
        (owner, start),
        reservation,
        arrange,
    )
    .map(|thread| thread.dispatch(cpu))
}

pub(crate) fn prepare_in_space(
    context: &mut ThreadContext,
    name: &'static str,
    entry: Entry,
    binding: Binding,
    (owner, start): (ProcessRef, Option<Start>),
    reservation: Option<Reservation>,
    arrange: impl FnOnce(&mut ThreadContext) -> bool,
) -> Result<Unstarted, SpaceSpawnError> {
    let refused = |reason, binding| SpaceSpawnError {
        reason,
        authority: task::release_uninstalled(binding),
    };
    let reservation = match reservation {
        Some(reserved) => reserved,
        None => match reserve(context, owner.world()) {
            Ok(reserved) => reserved,
            Err(reason) => return Err(refused(reason, binding)),
        },
    };
    assert!(
        reservation.debit.world.node() == owner.world(),
        "a thread reservation was used by a different world"
    );
    let prepared = Prepared {
        name,
        entry: (entry, 0),
        owner: Some(owner),
        start,
        #[cfg(feature = "vmx-smoke")]
        execution: Execution::Native,
    };
    let thread = match create_reserved(context, reservation, prepared) {
        Ok(thread) => thread,
        Err(reason) => return Err(refused(reason, binding)),
    };
    let held = resolved(thread);
    let bound = match task::bind_address_space(&held.task, binding) {
        Ok(bound) => bound,
        Err((reason, binding)) => {
            drop(held);
            discard(context, thread);
            return Err(refused(SpawnError::Task(reason), binding));
        }
    };
    held.program.lock_leaf().authority = Some(Authority::Bound(bound));
    if !arrange(context) {
        retire_unstarted(thread);
        let Some(Authority::Bound(bound)) = held.program.lock_leaf().authority.take() else {
            panic!("an unstarted thread lost its binding");
        };
        drop(held);
        let Ok(released) = task::release_address_space(bound) else {
            panic!("a retired task kept its address-space binding");
        };
        discard(context, thread);
        return Err(SpaceSpawnError {
            reason: SpawnError::Arrangement,
            authority: released,
        });
    }
    drop(held);
    Ok(Unstarted(thread))
}

pub(crate) fn current_start() -> Option<Start> {
    current()?.hold()?.program.lock_leaf().start
}

// Kept for the reaper: the status is the process's only if this thread turns out to be its last.
pub(crate) fn note_exit(status: u64) {
    if let Some(held) = current().and_then(ThreadRef::hold) {
        held.program.lock_leaf().status = Some(status);
    }
}

pub(crate) fn exit_status(thread: ThreadRef) -> Option<u64> {
    thread.hold()?.program.lock_leaf().status
}

// The reaper's: a dead thread off every processor gives its binding back through `give`, once.
pub(crate) fn unbind(
    thread: ThreadRef,
    give: impl FnOnce(Released) -> Result<(), Released>,
) -> bool {
    let Some(held) = thread.hold() else {
        return true;
    };
    let Some(authority) = held.program.lock_leaf().authority.take() else {
        return true;
    };
    let released = match authority {
        Authority::Released(released) => released,
        Authority::Bound(bound) => match task::release_address_space(bound) {
            Ok(released) => released,
            Err(bound) => {
                held.program.lock_leaf().authority = Some(Authority::Bound(bound));
                return false;
            }
        },
    };
    match give(released) {
        Ok(()) => true,
        Err(released) => {
            held.program.lock_leaf().authority = Some(Authority::Released(released));
            false
        }
    }
}

// Every refusal `task::retire` can give repeats on a retry, so the first one is terminal.
fn retire_unstarted(thread: ThreadRef) {
    if let Err(reason) = task::retire(&resolved(thread).task) {
        panic!("an unstarted thread's retirement was refused: {reason}");
    }
}

fn discard(context: &mut ThreadContext, thread: ThreadRef) {
    let _ = task::retire(&resolved(thread).task);
    assert!(
        release(context, thread),
        "a thread that never ran was borrowed"
    );
}

fn mark_runnable_on(thread: ThreadRef, selected: Option<usize>) {
    let saved = interrupt::disable();
    let now = time::scheduler_now_ns();
    let me = this_processor();
    let cpu = selected.unwrap_or_else(|| target_for(me));
    let held = resolved(thread);
    let debt = take_migration_debt(&held, me, cpu);
    let event = {
        let mut queue = QUEUES[cpu].lock_ranked();
        // Charged first, so the alarm below ends the running slice where it really ends.
        if cpu == me
            && let Some(current) = queue.current.clone()
        {
            queue.charge_current(&current, now);
        }
        sched(&held, |sched| {
            sched.cpu = cpu;
            sched.pinned |= selected.is_some();
        });
        queue.place(&held, debt);
        (cpu == me && queue.current.is_some()).then(|| queue.next_event(now))
    };
    drop(held);
    if cpu == me {
        if let Some(event) = event {
            reschedule_timer(event);
        }
    } else {
        notify(cpu);
    }
    saved.restore();
}

pub(crate) fn yield_now(context: &mut ThreadContext) {
    give_way(context, Mode::Yield, |_, _| ());
}

// End a matching server interval while the reply is still claimed, before waking the caller.
pub(crate) fn replying(caller: ThreadRef, generation: u64) {
    let saved = interrupt::disable();
    let mut queue = QUEUES[this_processor()].lock_ranked();
    let served = Served { caller, generation };
    if let Some(current) = queue.current.clone()
        && sched(&current, |s| {
            s.charge_to.is_some_and(|loan| loan.handed == served)
        })
    {
        queue.charge_current(&current, time::scheduler_now_ns());
        sched(&current, Sched::end_loan);
        queue.account_current(&current);
        #[cfg(feature = "selftest")]
        service_trace::publish(&queue);
    }
    drop(queue);
    saved.restore();
}

// The reader which takes a call can differ from the reader woken by its sender.
pub(crate) fn received_call(context: &mut ThreadContext, call: Option<(ThreadRef, u64)>) {
    let served = call.map(|(caller, generation)| Served { caller, generation });
    let Some(me) = current().and_then(ThreadRef::hold) else {
        return;
    };
    let current = sched(&me, |s| s.charge_to);
    if current.map(|loan| loan.handed) == served
        && current.is_none_or(|loan| loan.delivered() == Some(true))
    {
        return;
    }
    drop(me);
    let loan = served.and_then(|handed| {
        let source = handed.caller.hold()?;
        let (root, account, depth) = sched(&source, |s| s.charge_to)
            .filter(|loan| loan.delivered() == Some(true))
            .map_or((handed, handed.caller.world(), 1), |loan| {
                (loan.root, loan.account, loan.depth + 1)
            });
        if depth > MAX_LOAN_DEPTH {
            return None;
        }
        let payer = registry::hold(account)?;
        Some((
            Donation {
                root,
                handed,
                account,
                depth,
            },
            payer,
        ))
    });
    give_way(context, Mode::Preempt, |queue, current| {
        let valid = loan.filter(|(loan, _)| loan.delivered() == Some(true));
        sched(current, |s| {
            s.end_loan();
            if let Some((charge, payer)) = valid {
                s.lent = Some(payer);
                s.charge_to = Some(charge);
            }
        });
        queue.account_current(current);
    });
}

pub(crate) fn serve_world<R>(
    context: &mut ThreadContext,
    world: &Hold<World>,
    serve: impl FnOnce(&mut ThreadContext) -> R,
) -> R {
    let previous = service_account(context, Some(world.clone()));
    let result = serve(context);
    service_account(context, previous);
    result
}

fn service_account(context: &mut ThreadContext, payer: Option<Hold<World>>) -> Option<Hold<World>> {
    let Some(previous) = give_way(context, Mode::Preempt, |queue, current| {
        let previous = sched(current, |sched| {
            core::mem::replace(&mut sched.service, payer)
        });
        queue.account_current(current);
        previous
    }) else {
        panic!("file service has no thread");
    };
    previous
}

pub(crate) fn preempt(context: &mut ThreadContext) {
    give_way(context, Mode::Preempt, |_, _| ());
}

fn give_way<R>(
    context: &mut ThreadContext,
    mode: Mode,
    update: impl FnOnce(&mut RunQueue, &Resolved) -> R,
) -> Option<R> {
    // Interrupts off from decision to switch, or an expiry could act on a half-made decision.
    let saved = interrupt::disable();
    let now = time::scheduler_now_ns();
    let cpu = this_processor();
    let (next, event, result) = {
        let mut queue = QUEUES[cpu].lock(context);
        let Some(current) = queue.current.clone() else {
            drop(queue);
            saved.restore();
            return None;
        };
        queue.charge_current(&current, now);
        let result = update(&mut queue, &current);
        queue.wake_due(now);
        let next = queue
            .choose(mode)
            .filter(|next| next.at != current.at)
            .map(|next| {
                if !queue.is_idle(current.at) {
                    queue.requeue(&current);
                }
                queue.switch_in(cpu, next, now)
            });
        (next, queue.hand_over(), result)
    };

    reschedule_timer(event);
    if let Some(next) = next
        && let Err(reason) = task::switch_to(next)
    {
        panic!("a switch was refused: {reason}");
    }
    saved.restore();
    Some(result)
}

pub(crate) fn sleep_ms(context: &mut ThreadContext, milliseconds: u64) {
    if !time::is_calibrated() {
        return;
    }

    let mut saved = interrupt::disable();
    let wake_at = time::now_ns().saturating_add(milliseconds.saturating_mul(NANOSECONDS_PER_MS));
    // A loop: the halt below returns on any interrupt, and the deadline is what this promised.
    while time::is_calibrated() && time::now_ns() < wake_at {
        let Some(me) = current() else {
            reschedule_timer(Some(wake_at));
            if saved.were_enabled() {
                saved.wait_for_interrupt();
            }
            continue;
        };
        register(me, Some(wake_at));
        block(context, me, Some(wake_at), None);
        finish_wait(context, me, None);
    }
    saved.restore();
}

fn register(me: ThreadRef, deadline: Option<u64>) -> u64 {
    let held = resolved(me);
    let Some(word) = advance(&held, Event::Park) else {
        panic!("thread {} began a wait while not running", held.name);
    };
    let sequence = word.sequence();
    sched(&held, |sched| {
        sched.wait = Some(Wait { sequence, deadline });
    });
    sequence
}

// A wait a thread registered, which a waker ends by claiming its sequence.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Sleeper {
    thread: ThreadRef,
    sequence: u64,
}

impl Sleeper {
    // A stale sleeper's wait already ended, and claiming it changes nothing.
    pub(crate) fn wake(self) {
        let Some(held) = self.thread.hold() else {
            return;
        };
        // Armed always: a handler that woke it may return to ring 3 and strand the woken thread.
        if wake(&held, self.sequence) == Some(Wake::Waking) {
            reschedule_timer(Some(time::scheduler_now_ns()));
        }
    }
}

// Registers a wait, lets `arm` publish it where a waker finds it, and blocks until a waker or
// `until` ends it; a wait `arm` declines ends at once. `None` when no wait was registered.
pub(crate) fn wait_armed(
    context: &mut ThreadContext,
    until: Option<u64>,
    arm: impl FnOnce(Sleeper) -> bool,
) -> Option<Sleeper> {
    if until.is_some() && !time::is_calibrated() {
        return None;
    }
    let saved = interrupt::disable();
    let me = current().filter(|_| until.is_none_or(|deadline| time::now_ns() < deadline));
    let Some(me) = me else {
        saved.restore();
        return None;
    };
    let sleeper = Sleeper {
        thread: me,
        sequence: register(me, until),
    };
    if !arm(sleeper) || world::current_is_dying() {
        claim(&resolved(me), sleeper.sequence);
    }
    block(context, me, until, None);
    finish_wait(context, me, None);
    saved.restore();
    Some(sleeper)
}

// `ready` runs under the wait list's lock, so it may take only leaf locks no waker holds.
pub(crate) fn wait_on(
    context: &mut ThreadContext,
    list: &WaitList,
    until: Option<u64>,
    ready: impl Fn() -> bool,
) {
    wait_handing(context, list, until, ready, None);
}

// A claimed receiver competes under the caller's account, subject to normal selection.
pub(crate) fn wait_handing(
    context: &mut ThreadContext,
    list: &WaitList,
    until: Option<u64>,
    ready: impl Fn() -> bool,
    to: Option<Sleeper>,
) {
    let wake_instead = || {
        if let Some(to) = to {
            to.wake();
        }
    };
    if until.is_some() && !time::is_calibrated() {
        wake_instead();
        return;
    }
    let mut saved = interrupt::disable();
    if until.is_some_and(|deadline| time::now_ns() >= deadline) {
        wake_instead();
        saved.restore();
        return;
    }
    // The boot thread before its record: only an interrupt can change what it waits for.
    let Some(me) = current() else {
        wake_instead();
        if !ready() && saved.were_enabled() {
            saved.wait_for_interrupt();
        }
        saved.restore();
        return;
    };
    let sequence = {
        let mut links = list.lock(context);
        if ready() {
            drop(links);
            wake_instead();
            saved.restore();
            return;
        }
        let sequence = register(me, until);
        links.push(me);
        sequence
    };
    // After the registration a stop's walk may have missed, so an ending process's wait ends.
    if world::current_is_dying() {
        claim(&resolved(me), sequence);
    }
    block(context, me, until, to);
    finish_wait(context, me, Some(list));
    saved.restore();
}

// Interrupts are off and the word is at Parking; it returns once the wait has ended.
fn block(context: &mut ThreadContext, me: ThreadRef, until: Option<u64>, to: Option<Sleeper>) {
    let cpu = this_processor();
    // Claimed and off its last processor before this queue's lock, since that processor may still
    // be switching away from it.
    let handed = to.and_then(|to| {
        let held = to.thread.hold()?;
        if sched(&held, |sched| sched.pinned && sched.cpu != cpu) {
            to.wake();
            return None;
        }
        if claim(&held, to.sequence) != Some(Wake::Waking) {
            return None;
        }
        while held.task.is_on_cpu() {
            core::hint::spin_loop();
        }
        Some(held)
    });
    let now = time::scheduler_now_ns();
    let mut queue = QUEUES[cpu].lock(context);
    let Some(held) = queue.current.clone().filter(|current| current.at == me) else {
        panic!("a thread blocked while another ran");
    };
    queue.charge_current(&held, now);
    queue.wake_due(now);
    let average = queue.active.and_then(|account| queue.average(account));
    if advance(&held, Event::Block).is_none() {
        // A waker claimed the wait after it registered: it is over before it blocked.
        assert!(
            advance(&held, Event::Resume).is_some(),
            "a woken thread could not resume"
        );
        let event = queue.next_event(now);
        drop(queue);
        reschedule_timer(event);
        if let Some(handed) = handed {
            place_woken(&handed);
        }
        return;
    }
    let (entity, lag, donation, payer) = sched(&held, |sched| {
        sched.lag = sched.entity.lag(average.unwrap_or(0));
        let payer = handed.as_ref().map(|_| sched.world(&held._world).clone());
        sched.lent = None;
        (sched.entity, sched.lag, sched.charge_to, payer)
    });
    let call = Served {
        caller: me,
        generation: held.call.generation(),
    };
    if let Some(deadline) = until {
        queue.sleep(cpu, &held, deadline);
    }
    queue.leave_current();
    if let Some(next) = handed {
        if let Some(payer) = payer {
            let loan = Donation {
                root: donation.map_or(call, |donation| donation.root),
                handed: call,
                account: payer.node(),
                depth: donation.map_or(1, |donation| donation.depth + 1),
            };
            if loan.delivered().is_some() {
                sched(&next, |sched| {
                    sched.lent = Some(payer);
                    sched.entity = entity;
                    sched.lag = lag;
                    sched.charge_to = Some(loan);
                });
            }
        }
        let source = sched(&next, |sched| sched.cpu);
        let debt = if source == cpu {
            None
        } else {
            // The blocked caller is off the ready tree while the source queue is locked.
            drop(queue);
            let debt = take_migration_debt(&next, source, cpu);
            queue = QUEUES[cpu].lock(context);
            debt
        };
        sched(&next, |sched| sched.cpu = cpu);
        assert!(
            advance(&next, Event::Place).is_some(),
            "a handed thread could not be placed"
        );
        queue.place(&next, debt);
    }
    let next = queue
        .choose(Mode::Leave)
        .unwrap_or_else(|| panic!("processor {cpu} schedules without an idle thread"));
    drop(held);
    let claimed = queue.switch_in(cpu, next, now);
    let event = queue.hand_over();
    drop(queue);
    reschedule_timer(event);
    if let Err(reason) = task::switch_to(claimed) {
        panic!("a blocking switch was refused: {reason}");
    }
}

// Woken or not, the thread leaves every list its wait put it on.
fn finish_wait(context: &mut ThreadContext, me: ThreadRef, list: Option<&WaitList>) {
    let held = resolved(me);
    if let Some(cpu) = sched(&held, |sched| sched.sleeping_on) {
        QUEUES[cpu].lock(context).unlink_sleeper(cpu, &held);
    }
    if let Some(list) = list {
        list.lock(context).unlink(me);
    }
    sched(&held, |sched| sched.wait = None);
}

pub(crate) fn wake_waiters(list: &WaitList) -> usize {
    let mut woken = 0;
    {
        let mut links = list.lock_ranked();
        while let Some(waiter) = links.pop() {
            woken += usize::from(wake_linked(waiter));
        }
    }
    after_wake(woken > 0);
    woken
}

// The first link even when stale: a linked thread has not yet left its wait, so it runs past it.
pub(crate) fn wake_first(list: &WaitList) {
    let woken = {
        let mut links = list.lock_ranked();
        links.pop().is_some_and(wake_linked)
    };
    after_wake(woken);
}

// Under the list's lock; a linked thread whose wait already ended is skipped, as its sequence no
// longer matches.
fn wake_linked(waiter: ThreadRef) -> bool {
    let held = resolved(waiter);
    sched(&held, |sched| sched.wait)
        .is_some_and(|wait| matches!(wake(&held, wait.sequence), Some(Wake::Woken | Wake::Waking)))
}

// Armed always: a handler that woke it may return to ring 3 and strand the woken thread.
fn after_wake(woken: bool) {
    if woken {
        reschedule_timer(Some(time::scheduler_now_ns()));
    }
}

// A waiter claimed before it blocked resumes at its block; only a blocked one is placed.
fn wake(held: &Resolved, sequence: u64) -> Option<Wake> {
    let state = claim(held, sequence);
    if state == Some(Wake::Waking) {
        place_woken(held);
    }
    state
}

// Its stack and record stay its last processor's until the thread after it there lets them go.
fn place_woken(held: &Resolved) {
    while held.task.is_on_cpu() {
        core::hint::spin_loop();
    }
    let saved = interrupt::disable();
    let (previous, pinned) = sched(held, |sched| (sched.cpu, sched.pinned));
    let cpu = if pinned {
        previous
    } else {
        target_for(previous)
    };
    let debt = take_migration_debt(held, previous, cpu);
    sched(held, |sched| sched.cpu = cpu);
    let mut queue = QUEUES[cpu].lock_ranked();
    queue.place(held, debt);
    assert!(
        advance(held, Event::Place).is_some(),
        "a claimed thread could not be placed"
    );
    drop(queue);
    notify(cpu);
    saved.restore();
}

// It stands on the stack and tables its teardown frees, so the reaper does that work.
pub(crate) fn retire(context: &mut ThreadContext) -> ! {
    depart(context, true)
}

pub(crate) fn prepare_user_return(context: &mut ThreadContext) {
    let Some(process) = current_process().filter(|process| !process.is_dying()) else {
        retire(context);
    };
    clock_of(process.world()).now_ns();
}

// A thread's record lies in its world's arena, so the world's generation outlasts the thread.
fn clock_of(world: NodeRef) -> &'static WorldClock {
    registry::clock(world)
        .unwrap_or_else(|| panic!("a thread outlived the generation of its world's node"))
}

fn earliest(one: Option<u64>, other: Option<u64>) -> Option<u64> {
    match (one, other) {
        (Some(one), Some(other)) => Some(one.min(other)),
        (only, None) | (None, only) => only,
    }
}

// `try_lock`: the caller is the panic handler, and the panicking code may hold this.
pub(crate) fn current_name() -> &'static str {
    match NAMES[this_processor()].try_lock_leaf() {
        Some(name) if !name.is_empty() => *name,
        Some(_) => "unnamed",
        None => "unknown",
    }
}

// A cleared interrupted flag prevents only the switch; a ring 3 frame switches in its handoff.
pub(crate) fn reschedule(frame: &TrapFrame) -> interrupt::TrapExit {
    let now = time::scheduler_now_ns();
    let switchable = frame.was_interruptible() && !frame.is_from_user();
    let cpu = this_processor();
    let (next, event) = {
        let mut queue = QUEUES[cpu].lock_ranked();
        let Some(current) = queue.current.clone() else {
            return interrupt::TrapExit::resume();
        };
        queue.charge_current(&current, now);
        queue.wake_due(now);
        let next = switchable
            .then(|| queue.choose(Mode::Preempt))
            .flatten()
            .filter(|next| next.at != current.at)
            .map(|next| {
                if !queue.is_idle(current.at) {
                    queue.requeue(&current);
                }
                queue.switch_in(cpu, next, now)
            });
        (next, queue.hand_over())
    };

    reschedule_timer(event);
    match next {
        Some(next) => interrupt::TrapExit::switch(next, frame)
            .unwrap_or_else(|reason| panic!("a preemption was refused: {reason}")),
        None => interrupt::TrapExit::resume(),
    }
}

fn reschedule_timer(event: Option<u64>) {
    match event {
        Some(deadline) => time::arm_at(deadline),
        None => time::disarm(),
    }
}

pub(crate) fn exit(context: &mut ThreadContext) -> ! {
    depart(context, false)
}

// A retirement counts only once its reap is pending, so no check sees one with the reaper idle.
fn depart(context: &mut ThreadContext, retiring: bool) -> ! {
    // Never restored: an expiry before the switch would find a thread neither running nor free.
    let _off = interrupt::disable();
    let Some(me) = current() else {
        panic!("a thread with no record cannot exit");
    };
    let held = resolved(me);
    assert!(held.entry.is_some(), "the boot thread cannot exit");
    crate::reaper::submit(me);
    #[cfg(feature = "selftest")]
    if retiring {
        RETIREMENTS.fetch_add(1, Ordering::AcqRel);
    }
    #[cfg(not(feature = "selftest"))]
    let _ = retiring;
    let now = time::scheduler_now_ns();
    let cpu = this_processor();
    let mut queue = QUEUES[cpu].lock(context);
    // Charged before it leaves, so the last slice is accounted like every other.
    queue.charge_current(&held, now);
    queue.wake_due(now);
    assert!(
        advance(&held, Event::Exit).is_some(),
        "an exiting thread was not running"
    );
    // This stack never unwinds, and the reaper frees the record only once no hold borrows it.
    queue.leave_current();
    sched(&held, |sched| {
        sched.end_loan();
        sched.service = None;
    });
    drop(held);
    let Some(next) = queue.choose(Mode::Leave) else {
        panic!("nothing is runnable after a thread exited");
    };
    let claimed = queue.switch_in(cpu, next, now);
    let event = queue.hand_over();
    drop(queue);
    reschedule_timer(event);
    let reason = task::exit_to(claimed);
    panic!("an exit switch was refused: {reason}");
}

fn start(context: &mut ThreadContext, _: usize) -> ! {
    let entry = current()
        .and_then(ThreadRef::hold)
        .and_then(|held| held.entry);
    match entry {
        Some((entry, argument)) => entry(context, argument),
        None => panic!("a thread started with no entry"),
    }
    exit(context)
}

// Dead and off its processor: what the reaper and teardown wait for. A thread already gone counts.
pub(crate) fn is_off_cpu(thread: ThreadRef) -> bool {
    thread
        .hold()
        .is_none_or(|held| held.task.is_dead() && !held.task.is_on_cpu())
}

pub(crate) fn owner(thread: ThreadRef) -> Option<ProcessRef> {
    thread.hold().and_then(|held| held.owner)
}

pub(crate) fn link_reap(
    thread: ThreadRef,
    next: Option<crate::reaper::Exited>,
) -> Option<crate::reaper::Exited> {
    sched_of(thread, |sched| {
        core::mem::replace(&mut sched.reap_next, next)
    })
}

// The record leaves its pool, then the stack is unmapped and its frames wait for their flush.
pub(crate) fn release(context: &mut ThreadContext, thread: ThreadRef) -> bool {
    let Some(world) = registry::hold(thread.world) else {
        return true;
    };
    let linked = leave(&world, thread.thread);
    let removed = match world.threads.destroy(thread.thread) {
        Ok(Some(removed)) => removed,
        Ok(None) | Err(Removal::Borrowed) => {
            if linked {
                join(&world, thread.thread);
            }
            return false;
        }
        Err(Removal::Refused(Refusal::Stale)) => return true,
        Err(Removal::Refused(reason)) => panic!("a thread record refused its removal: {reason}"),
    };
    let Thread { task, .. } = removed;
    mem::unmap_task(context, task).release(context);
    world.credit_thread();
    drop(world);
    #[cfg(feature = "selftest")]
    LIVE.fetch_sub(1, Ordering::AcqRel);
    true
}
