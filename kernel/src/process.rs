mod loader;
mod observation;
mod restore;
mod spawn;
mod teardown;

use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use native_abi::ring::status;

use boot_record::{Exit, Record};
use world_tree::{NodeRef, ProcessState, ProcessStep, Status, WorldState};
use wost::arch::current::task::Released;
use wost::mm::pool::Earmark;
use wost::mm::slab::{Hold, Refusal, Removal};
use wost::sync::{Leaf, SpinLock};

use crate::arena::Local;
use crate::handle::TableRef;
use crate::queue::QueueRef;
use crate::space::Space;
use crate::thread::{self, SpawnError, Start, ThreadContext, ThreadRef};
use crate::trace::{self, Kind};
use crate::user::Launch;
use crate::world::{MappingPermit, Recording, World, registry};

pub(crate) use loader::{Image, spawn_loader};
#[cfg(feature = "selftest")]
pub(crate) use observation::Rites;
pub(crate) use observation::{
    Observation, ObservationRef, Observer, Waiter, Watched, ending, release,
};
pub(crate) use restore::Frozen;
pub(crate) use spawn::{Begin, Refusal as SpawnRefusal, spawn};

// A process's table and queue in its world; each goes when its last reference does.
#[derive(Debug)]
pub(crate) struct Objects {
    pub(crate) table: TableRef,
    pub(crate) ring: QueueRef,
}

impl Objects {
    // Idempotent, so a teardown refused by a passing hold retries it whole.
    #[must_use = "a refused destroy leaves an object for a retry"]
    fn destroy(&self) -> bool {
        let ring = self.ring.destroy();
        let table = self.table.destroy();
        ring && table
    }
}

impl Drop for Objects {
    fn drop(&mut self) {
        let destroyed = self.destroy();
        assert!(
            destroyed,
            "a process's objects outlived their last reference"
        );
    }
}

#[derive(Debug)]
struct Life {
    state: ProcessState,
    step: ProcessStep,
    // Set by the thread that ends the process, or by the reaper for its last thread; the teardown
    // turns it into the status.
    ending: Option<Record>,
    reap_next: Option<crate::reaper::Exited>,
    // Threads whose record the reaper has not yet released.
    threads: u32,
    // The first entry of its table, placed as its first thread was admitted.
    bootstrap: u64,
    continuation: Option<restore::Continuation>,
    // Taken while the table and ring still live; observable only once the record is gone.
    #[cfg(feature = "selftest")]
    rites: Option<Rites>,
}

#[derive(Debug)]
pub(crate) struct Process {
    owner: NodeRef,
    launch: Launch,
    observer: Observer,
    objects: Objects,
    life: SpinLock<Leaf, Life>,
    ending: AtomicBool,
    event: AtomicU64,
    waiters: crate::wait::WaitQueue,
    // The address space and everything mapped in it, until the teardown clears it.
    space: SpinLock<Leaf, Seat>,
    space_epoch: AtomicU64,
    space_waiters: crate::wait::WaitQueue,
}

#[derive(Debug)]
struct Seat {
    space: Option<Space>,
    // An operation has the space and withdraws every revoked record before it puts it back.
    out: bool,
    // An owner revoked a mapping while the space was out.
    revoked: bool,
}

impl Process {
    fn new(owner: NodeRef, launch: Launch, observer: Observer, objects: Objects) -> Self {
        Self {
            owner,
            launch,
            observer,
            objects,
            ending: AtomicBool::new(false),
            event: AtomicU64::new(1),
            waiters: crate::wait::WaitQueue::new(),
            life: SpinLock::new(Life {
                state: ProcessState::Running,
                step: ProcessStep::Exit,
                ending: None,
                threads: 0,
                reap_next: None,
                bootstrap: 0,
                continuation: None,
                #[cfg(feature = "selftest")]
                rites: None,
            }),
            space: SpinLock::new(Seat {
                space: None,
                out: false,
                revoked: false,
            }),
            space_epoch: AtomicU64::new(0),
            space_waiters: crate::wait::WaitQueue::new(),
        }
    }

    pub(crate) fn launch(&self) -> Launch {
        Launch {
            bootstrap_handle: self.life.lock_leaf().bootstrap,
            ..self.launch
        }
    }

    pub(crate) const fn objects(&self) -> &Objects {
        &self.objects
    }

    // The first thread is bound and its space installed: from here the teardown owns both.
    pub(crate) fn commit(&self, permit: &MappingPermit<'_>, space: Space, bootstrap: u64) {
        assert!(
            permit.belongs_to(self.owner),
            "a process committed a foreign space"
        );
        {
            let mut life = self.life.lock_leaf();
            life.threads = 1;
            life.bootstrap = bootstrap;
        }
        let mut seat = self.space.lock_leaf();
        assert!(
            seat.space.is_none() && !seat.out,
            "a process was given a second address space"
        );
        seat.space = Some(space);
    }

    // Another thread joins, unless the process is ending.
    pub(crate) fn join(&self) -> bool {
        let mut life = self.life.lock_leaf();
        let open = life.state == ProcessState::Running && life.ending.is_none();
        if open {
            life.threads += 1;
        }
        open
    }

    // The space leaves the process for one operation, so no lock is held while it maps or waits;
    // `None` while another operation has it.
    pub(crate) fn with_space<R>(
        &self,
        context: &mut ThreadContext,
        permit: &MappingPermit<'_>,
        operate: impl FnOnce(&mut ThreadContext, &mut Space) -> R,
    ) -> Option<R> {
        let mut space = self.take_space(permit)?;
        let result = operate(context, &mut space);
        self.settle(context, permit, Some(space));
        Some(result)
    }

    pub(crate) fn space_is_out(&self) -> bool {
        self.space.lock_leaf().out
    }

    pub(crate) fn write_private(&self, context: &mut ThreadContext, at: u64) -> bool {
        loop {
            if self.is_ending() || crate::world::current_is_dying() {
                return false;
            }
            let epoch = self.space_epoch.load(Ordering::Acquire);
            let Some(world) = registry::hold(self.owner) else {
                return false;
            };
            let Some(permit) = world.mapping_write(context) else {
                return false;
            };
            let handled = self.with_space(context, &permit, |context, space| {
                let private = space.write_private(context, at);
                let object = space.writable_object_at(at);
                let writable = object.is_some() && space.writable_leaf_at(at);
                (private, object, writable)
            });
            let Some((private, object, writable)) = handled else {
                drop(permit);
                self.space_waiters.wait_unless(context, || {
                    self.space_epoch.load(Ordering::Acquire) != epoch || self.is_ending()
                });
                continue;
            };
            if private || writable {
                return true;
            }
            return object.is_some_and(|memory| {
                crate::memory::promote_cow(context, &world, &permit, memory).is_ok_and(|done| done)
            });
        }
    }

    fn take_space(&self, permit: &MappingPermit<'_>) -> Option<Space> {
        assert!(
            permit.belongs_to(self.owner),
            "a process lent a foreign space"
        );
        let mut seat = self.space.lock_leaf();
        let space = seat.space.take()?;
        seat.out = true;
        Some(space)
    }

    // Every record revoked while the space was out comes down before it goes back, or before the
    // process is left with none, so the space never returns while a revocation waits.
    fn settle(
        &self,
        context: &mut ThreadContext,
        permit: &MappingPermit<'_>,
        mut space: Option<Space>,
    ) {
        assert!(
            permit.belongs_to(self.owner),
            "a process settled a foreign space"
        );
        loop {
            {
                let mut seat = self.space.lock_leaf();
                if !seat.revoked {
                    seat.space = space;
                    seat.out = false;
                    drop(seat);
                    self.space_epoch.fetch_add(1, Ordering::Release);
                    self.space_waiters.wake_all();
                    return;
                }
                seat.revoked = false;
            }
            if let Some(space) = space.as_mut() {
                space.withdraw_revoked(context);
            }
        }
    }

    // The owner's side of a revocation: left for whichever operation has the space out, or done
    // here with the space.
    pub(crate) fn revoke(&self, context: &mut ThreadContext) {
        let Some(world) = registry::hold(self.owner) else {
            return;
        };
        let Some(permit) = world.mapping_read(context) else {
            return;
        };
        let space = {
            let mut seat = self.space.lock_leaf();
            seat.revoked = true;
            if seat.out {
                return;
            }
            seat.out = true;
            seat.space.take()
        };
        self.settle(context, &permit, space);
    }

    // A thread's binding goes back to the space; refused while the space is out.
    pub(crate) fn give_back(&self, released: Released) -> Result<(), Released> {
        match self.space.lock_leaf().space.as_mut() {
            Some(space) => space.address().unbind(released),
            None => Err(released),
        }
    }

    fn record_ending(&self, life: &mut Life, world: NodeRef, ending: Record) {
        if life.ending.is_none() && registry::state(world) == Some(WorldState::Live) {
            life.ending = Some(ending);
            self.ending.store(true, Ordering::Release);
        }
    }

    pub(crate) fn is_ending(&self) -> bool {
        self.ending.load(Ordering::Acquire)
    }

    pub(crate) fn event_count(&self) -> u64 {
        self.event.load(Ordering::Acquire)
    }

    // The caller wakes the threads in `EventWait`; the ring's reads are woken here.
    fn advance_event(&self) -> Result<u64, u32> {
        let previous = self
            .event
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |value| {
                (value < ProcessRef::LAST_EVENT).then_some(value + 1)
            })
            .map_err(|_| status::LIMIT)?;
        self.objects.ring.event_advanced();
        Ok(previous + 1)
    }
}

// Names a process by its world and its place in that world's arena.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ProcessRef {
    world: NodeRef,
    process: Local<Process>,
}

impl ProcessRef {
    // The count stays positive as the signed word a call returns.
    pub(crate) const LAST_EVENT: u64 = i64::MAX as u64;

    pub(crate) fn to_words(self) -> [u64; 2] {
        [
            u64::from(self.world.node) << u32::BITS | u64::from(self.world.generation),
            self.process.to_bits(),
        ]
    }

    pub(crate) fn from_words([world, process]: [u64; 2]) -> Self {
        Self {
            world: NodeRef {
                node: (world >> u32::BITS) as u32,
                generation: world as u32,
            },
            process: Local::from_bits(process),
        }
    }

    pub(crate) fn create(
        earmark: &mut Earmark,
        world_ref: NodeRef,
        world: &World,
        launch: Launch,
        observer: Observer,
        objects: Objects,
    ) -> Self {
        let process = world.processes.insert(earmark, || {
            Process::new(world_ref, launch, observer, objects)
        });
        Self {
            world: world_ref,
            process,
        }
    }

    pub(crate) const fn world(self) -> NodeRef {
        self.world
    }

    fn record_start(self) {
        trace::record(Kind::ProcessStarted, self.traced(), 0);
    }

    fn traced(self) -> u64 {
        trace::named(self.world, self.process.to_bits())
    }

    pub(crate) fn hold(self) -> Option<(Hold<World>, Hold<Process>)> {
        let world = registry::hold(self.world)?;
        let process = world.processes.hold(self.process)?;
        Some((world, process))
    }

    pub(crate) fn record_ending(self, ending: Record) {
        if let Some((_world, process)) = self.hold() {
            process.record_ending(&mut process.life.lock_leaf(), self.world, ending);
        }
    }

    pub(crate) fn event_signal(self) -> Result<u64, u32> {
        let (_world, process) = self.hold().ok_or(status::DEAD)?;
        let count = process.advance_event()?;
        process.waiters.wake_all();
        Ok(count)
    }

    // As `event_signal`, for a caller that must not pay for however many threads wait here.
    pub(crate) fn event_raise(self) -> Result<(), u32> {
        let world = registry::hold(self.world).ok_or(status::DEAD)?;
        // Refused once the record is condemned, so a loop of raises cannot keep it borrowed.
        let process = world
            .processes
            .hold_referenced(self.process)
            .ok_or(status::DEAD)?;
        if process.is_ending() || registry::state(self.world) != Some(WorldState::Live) {
            return Err(status::DEAD);
        }
        process.advance_event()?;
        process.waiters.wake_from_outside();
        Ok(())
    }

    pub(crate) fn event_wait(
        self,
        context: &mut ThreadContext,
        after: u64,
        world_deadline: u64,
    ) -> Result<u64, u32> {
        let (world, process) = self.hold().ok_or(status::DEAD)?;
        let clock = registry::clock(self.world).ok_or(status::DEAD)?;
        let deadline = clock.to_host_ns(world_deadline);
        loop {
            if process.is_ending() || registry::state(self.world) != Some(WorldState::Live) {
                return Err(status::DEAD);
            }
            let seen = process.event_count();
            if seen != after {
                return Ok(seen);
            }
            if seen == Self::LAST_EVENT {
                return Err(status::LIMIT);
            }
            if !crate::time::is_calibrated() {
                return Err(status::UNAVAILABLE);
            }
            if clock.decision_ns() >= deadline {
                return Err(status::TIMED_OUT);
            }
            // A replay never sleeps here: its log says what the wait ended with. Otherwise recheck
            // before linking under the wait-list lock, closing the observation-to-park race.
            if world.recording().and_then(Recording::replaying).is_none() {
                process
                    .waiters
                    .wait_until(context, Some(deadline), || process.event_count() != after);
                process.waiters.pass_on();
            }
            if let Some(recording) = world.recording() {
                recording.turn(context, clock);
            }
        }
    }

    // A thread of this process from a start its space admits, bound to the space and charged to
    // the world's threads limit.
    pub(crate) fn spawn_thread(
        self,
        context: &mut ThreadContext,
        start: Start,
        cpu: Option<usize>,
    ) -> Result<(), ThreadRefusal> {
        let (world, process) = self.hold().ok_or(ThreadRefusal::Ended)?;
        let permit = world.mapping_read(context).ok_or(ThreadRefusal::Ended)?;
        let binding = process
            .with_space(context, &permit, |_, space| {
                if !space.admits_thread(&world, start.entry, start.stack) {
                    return Err(ThreadRefusal::Denied);
                }
                space.address().bind().map_err(|_| ThreadRefusal::Denied)
            })
            .ok_or(ThreadRefusal::Busy)??
            .with_counter(world.counter());
        drop(permit);
        drop(world);
        let spawned = thread::spawn_in_space(
            context,
            "thread",
            crate::user::begin,
            binding,
            (self, Some(start), cpu),
            None,
            |_| process.join(),
        );
        let Err(failure) = spawned else {
            return Ok(());
        };
        // The space is out only for another thread's or a revoker's bounded operation.
        let mut released = failure.authority;
        while let Err(unreturned) = process.give_back(released) {
            released = unreturned;
            thread::yield_now(context);
        }
        Err(match failure.reason {
            SpawnError::Limit => ThreadRefusal::Limit,
            SpawnError::Memory(_) | SpawnError::Stack(_) => ThreadRefusal::NoMemory,
            SpawnError::Arrangement => ThreadRefusal::Ended,
            SpawnError::Unavailable | SpawnError::Task(_) => ThreadRefusal::Denied,
        })
    }

    pub(crate) fn is_dying(self) -> bool {
        registry::state(self.world) != Some(WorldState::Live) || self.is_ending()
    }

    pub(crate) fn is_ending(self) -> bool {
        self.hold().is_none_or(|(_, process)| process.is_ending())
    }

    fn reaping(self) -> Hold<Process> {
        let Some((_, process)) = self.hold() else {
            panic!("the reaper lost a process before its teardown");
        };
        process
    }

    pub(crate) fn unbind(self, exited: ThreadRef) -> bool {
        let process = self.reaping();
        thread::unbind(exited, |released| process.give_back(released))
    }

    // Only the successful removal of a thread record counts it out, even on a retry.
    pub(crate) fn depart(self, status: Option<u64>) -> bool {
        let process = self.reaping();
        let mut life = process.life.lock_leaf();
        life.threads -= 1;
        if life.threads != 0 {
            return false;
        }
        if let Some(status) = status {
            process.record_ending(&mut life, self.world, Record::Exit(Exit { status }));
        }
        true
    }

    pub(crate) fn link_reap(
        self,
        next: Option<crate::reaper::Exited>,
    ) -> Option<crate::reaper::Exited> {
        let process = self.reaping();
        core::mem::replace(&mut process.life.lock_leaf().reap_next, next)
    }

    pub(crate) fn finish(self, context: &mut ThreadContext) -> bool {
        teardown::finish(self, context)
    }

    // `false` while a hold still borrows the record; a record already gone counts as destroyed.
    pub(crate) fn destroy(self) -> bool {
        registry::hold(self.world).is_none_or(|world| {
            matches!(
                world.processes.destroy(self.process),
                Ok(_) | Err(Removal::Refused(Refusal::Stale))
            )
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ThreadRefusal {
    // The start is not executable or the stack not writable in the caller's space.
    Denied,
    // Another thread of the process has the space for an operation.
    Busy,
    Limit,
    NoMemory,
    // The process is ending.
    Ended,
}

// The status an ending records: what the program asked for, or what stopped it.
fn status_of(ending: Option<Record>) -> Status {
    match ending {
        Some(Record::Exit(exit)) => Status::Exited(exit.status),
        Some(Record::Fault(fault)) => {
            Status::Faulted(u8::try_from(fault.vector).unwrap_or(u8::MAX))
        }
        _ => Status::Killed,
    }
}
