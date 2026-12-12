use core::sync::atomic::{AtomicBool, Ordering};

use world_tree::{NodeRef, Progress, WorldStep};
use wost::mm::pool;
use wost::sync::SpinLock;

use crate::process::ProcessRef;
use crate::rank;
use crate::thread::{self, ThreadContext, ThreadRef};
use crate::time::{self, NANOSECONDS_PER_MS};
use crate::wait::WaitQueue;
use crate::world;

// An arena node holds its world's teardown, one collection each of its world's endpoints, memory
// objects and staged spaces, and one of each collection left by the node's last world, which the
// next round pops, so the ring cannot overflow.
const DEPTH: usize = 7 * pool::capacity() as usize;

#[derive(Clone, Copy, Debug)]
enum Work {
    World(NodeRef, WorldStep),
    Endpoints(NodeRef),
    Memories(NodeRef),
    Spaces(NodeRef),
}

// A pending teardown lives on the record that still needs it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Exited {
    Thread(ThreadRef),
    Process(ProcessRef),
}

impl Exited {
    fn link(self, next: Option<Self>) -> Option<Self> {
        match self {
            Self::Thread(thread) => thread::link_reap(thread, next),
            Self::Process(process) => process.link_reap(next),
        }
    }

    fn step(self, context: &mut ThreadContext) -> Option<Self> {
        let owner = match self {
            Self::Thread(thread) => {
                if !thread::is_off_cpu(thread) {
                    return Some(self);
                }
                let Some(owner) = thread::owner(thread) else {
                    return (!thread::release(context, thread)).then_some(self);
                };
                if !owner.unbind(thread) {
                    return Some(self);
                }
                let status = thread::exit_status(thread);
                if !thread::release(context, thread) {
                    return Some(self);
                }
                if !owner.depart(status) {
                    return None;
                }
                owner
            }
            Self::Process(owner) => owner,
        };
        (!owner.finish(context)).then_some(Self::Process(owner))
    }
}

#[derive(Debug)]
struct Pending {
    first: Option<Exited>,
    last: Option<Exited>,
    exits: usize,
    entries: [Option<Work>; DEPTH],
    head: usize,
    len: usize,
    // Taken out for a round of steps and not yet done or returned to the tail.
    stepping: usize,
}

static REQUESTED: AtomicBool = AtomicBool::new(false);
static WORKER: WaitQueue = WaitQueue::new();

static PENDING: SpinLock<rank::Reap, Pending> = SpinLock::new(Pending {
    first: None,
    last: None,
    exits: 0,
    entries: [None; DEPTH],
    head: 0,
    len: 0,
    stepping: 0,
});

impl Pending {
    fn push_exit(&mut self, exited: Exited) {
        match self.last {
            Some(last) => {
                assert!(
                    last.link(Some(exited)).is_none(),
                    "the reaper tail already had a successor"
                );
            }
            None => self.first = Some(exited),
        }
        self.last = Some(exited);
        self.exits += 1;
    }

    fn pop_exit(&mut self) -> Option<Exited> {
        let first = self.first?;
        self.first = first.link(None);
        if self.first.is_none() {
            self.last = None;
        }
        self.exits -= 1;
        self.stepping += 1;
        Some(first)
    }

    fn push(&mut self, work: Work) {
        assert!(
            self.len < DEPTH,
            "more world teardowns are pending than arenas exist"
        );
        let at = (self.head + self.len) % DEPTH;
        self.entries[at] = Some(work);
        self.len += 1;
    }

    fn pop(&mut self) -> Option<Work> {
        if self.len == 0 {
            return None;
        }
        let taken = self.entries[self.head].take();
        self.head = (self.head + 1) % DEPTH;
        self.len -= 1;
        self.stepping += 1;
        taken
    }
}

// From the exiting thread, interrupts off, before it leaves its processor.
pub(crate) fn submit(context: &mut ThreadContext, exited: ThreadRef) {
    PENDING.lock(context).push_exit(Exited::Thread(exited));
    request();
}

// Once per world, when its condemned chain turns non-empty.
pub(crate) fn submit_endpoints(node: NodeRef) {
    PENDING.lock_ranked().push(Work::Endpoints(node));
    request();
}

// Once per world while no collection of its doomed memory objects is queued.
pub(crate) fn submit_memories(node: NodeRef) {
    PENDING.lock_ranked().push(Work::Memories(node));
    request();
}

// Once per world while no collection of its condemned staged spaces is queued.
pub(crate) fn submit_spaces(node: NodeRef) {
    PENDING.lock_ranked().push(Work::Spaces(node));
    request();
}

pub(crate) fn submit_world(node: NodeRef) {
    PENDING
        .lock_ranked()
        .push(Work::World(node, WorldStep::Kill));
    request();
}

fn request() {
    if !REQUESTED.swap(true, Ordering::Release) {
        WORKER.wake_one();
    }
}

pub(crate) fn start(context: &mut ThreadContext) -> bool {
    match thread::spawn(context, "reaper", work_forever, 0) {
        Ok(_) => true,
        Err(reason) => {
            crate::warn!("kernel: no reaper: {reason}; user launch is unavailable");
            false
        }
    }
}

fn work_forever(context: &mut ThreadContext, _: usize) {
    let mut retry = false;
    loop {
        if REQUESTED.swap(false, Ordering::Acquire) || retry {
            let (pending, progressed) = run(context);
            retry = pending;
            if pending && progressed {
                thread::yield_now(context);
                continue;
            }
        }
        if retry && !time::is_calibrated() {
            thread::yield_now(context);
            continue;
        }
        let until = retry.then(|| time::now_ns().saturating_add(NANOSECONDS_PER_MS));
        WORKER.wait_until(context, until, || REQUESTED.load(Ordering::Acquire));
    }
}

// One round in submission order: each exit is reaped and each world steps until it must wait,
// or it rejoins the tail for the next.
fn run(context: &mut ThreadContext) -> (bool, bool) {
    let mut progressed = false;
    let round = PENDING.lock(context).exits;
    for _ in 0..round {
        let Some(exited) = PENDING.lock(context).pop_exit() else {
            break;
        };
        let retry = exited.step(context);
        progressed |= retry != Some(exited);
        let mut pending = PENDING.lock(context);
        pending.stepping -= 1;
        if let Some(retry) = retry {
            pending.push_exit(retry);
        }
    }
    let round = PENDING.lock(context).len;
    for _ in 0..round {
        let Some(mut work) = PENDING.lock(context).pop() else {
            break;
        };
        let done = match &mut work {
            Work::Endpoints(node) => {
                crate::channel::collect(*node);
                true
            }
            Work::Memories(node) => {
                crate::memory::collect(context, *node);
                true
            }
            Work::Spaces(node) => {
                crate::space::staged::collect(context, *node);
                true
            }
            Work::World(node, step) => loop {
                match world::step(context, *node, *step) {
                    Progress::Done if *step == WorldStep::Finished => break true,
                    Progress::Done => {
                        *step = step.next(Progress::Done);
                        progressed = true;
                    }
                    Progress::Pending => break false,
                }
            },
        };
        progressed |= done;
        let mut pending = PENDING.lock(context);
        pending.stepping -= 1;
        if !done {
            pending.push(work);
        }
    }
    let pending = PENDING.lock(context);
    (pending.exits + pending.len > 0, progressed)
}

#[cfg(any(feature = "selftest", feature = "ipc-bench"))]
pub(crate) fn is_idle() -> bool {
    let pending = PENDING.lock_leaf();
    pending.exits == 0 && pending.len == 0 && pending.stepping == 0
}
