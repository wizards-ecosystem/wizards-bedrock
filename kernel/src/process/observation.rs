use core::sync::atomic::{AtomicU32, Ordering};

use native_abi::limits::OBSERVERS;
use world_tree::{Admission, NodeRef, Status};
use wost::mm::pool::Earmark;
use wost::mm::slab::Removal;
use wost::sync::{Leaf, SpinLock};

use crate::arena::Local;
use crate::queue::QueueRef;
use crate::world::{World, registry};

// A `Wait` pending in a queue of the observation's own world, named by its slot and never-reused id.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Waiter {
    pub(crate) queue: QueueRef,
    pub(crate) pending: usize,
    pub(crate) id: u64,
}

pub(crate) type Waiters = [Option<Waiter>; OBSERVERS as usize];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Watched {
    Ended(Status),
    Waiting,
    Full,
}

#[derive(Debug)]
struct Watch {
    status: Option<Status>,
    waiters: Waiters,
}

// Where a process's status lands, in the spawner's world; the process holds only a weak name.
#[derive(Debug)]
pub(crate) struct Observation {
    watch: SpinLock<Leaf, Watch>,
    recorded: AtomicU32,
    #[cfg(feature = "selftest")]
    rites: SpinLock<Leaf, Option<Rites>>,
}

// What a teardown saw of a program as it released it, for the self-tests to compare.
#[cfg(feature = "selftest")]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rites {
    pub(crate) handles: usize,
    pub(crate) served: usize,
    pub(crate) ending: Option<boot_record::Record>,
}

impl Observation {
    pub(crate) const fn new() -> Self {
        Self {
            watch: SpinLock::new(Watch {
                status: None,
                waiters: [None; OBSERVERS as usize],
            }),
            recorded: AtomicU32::new(0),
            #[cfg(feature = "selftest")]
            rites: SpinLock::new(None),
        }
    }

    // Written once, and the waiters registered before it are handed back to be answered; a second
    // status is refused and changes nothing.
    pub(crate) fn record(&self, status: Status) -> Option<Waiters> {
        let mut watch = self.watch.lock_leaf();
        if watch.status.is_some() {
            return None;
        }
        watch.status = Some(status);
        self.recorded.fetch_add(1, Ordering::Release);
        Some(core::mem::replace(
            &mut watch.waiters,
            [None; OBSERVERS as usize],
        ))
    }

    // Under the lock the status is written under, so a wait registered here is answered by it.
    pub(crate) fn watch(&self, waiter: Waiter) -> Watched {
        let mut watch = self.watch.lock_leaf();
        if let Some(status) = watch.status {
            return Watched::Ended(status);
        }
        match watch.waiters.iter_mut().find(|slot| slot.is_none()) {
            Some(free) => {
                *free = Some(waiter);
                Watched::Waiting
            }
            None => Watched::Full,
        }
    }

    // A wait that ended otherwise gives its slot back.
    pub(crate) fn unwatch(&self, queue: QueueRef, id: u64) {
        let mut watch = self.watch.lock_leaf();
        for slot in &mut watch.waiters {
            if slot.is_some_and(|waiter| waiter.queue == queue && waiter.id == id) {
                *slot = None;
            }
        }
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn status(&self) -> Option<Status> {
        self.watch.lock_leaf().status
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn recorded(&self) -> u32 {
        self.recorded.load(Ordering::Acquire)
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn keep_rites(&self, rites: Rites) {
        *self.rites.lock_leaf() = Some(rites);
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn rites(&self) -> Option<Rites> {
        *self.rites.lock_leaf()
    }
}

// The process's weak name for its observation, in the spawner's world.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Observer {
    world: NodeRef,
    observation: Local<Observation>,
}

// The spawner's strong reference; dropping it ends the observation once the process is done with it.
#[derive(Debug)]
pub(crate) struct ObservationRef {
    world: NodeRef,
    observation: Local<Observation>,
}

impl ObservationRef {
    pub(crate) fn create(earmark: &mut Earmark, world_ref: NodeRef, world: &World) -> Self {
        Self {
            world: world_ref,
            observation: world.observations.insert(earmark, Observation::new),
        }
    }

    pub(crate) const fn observer(&self) -> Observer {
        Observer {
            world: self.world,
            observation: self.observation,
        }
    }

    pub(crate) const fn local(&self) -> Local<Observation> {
        self.observation
    }

    // The strong reference becomes a process handle's.
    pub(crate) fn into_handle(self) -> Local<Observation> {
        let observation = self.observation;
        core::mem::forget(self);
        observation
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn status(&self) -> Option<Status> {
        let world = registry::hold(self.world)?;
        world.observations.hold(self.observation)?.status()
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn recorded(&self) -> u32 {
        registry::hold(self.world)
            .and_then(|world| world.observations.hold(self.observation))
            .map_or(0, |observation| observation.recorded())
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn rites(&self) -> Option<Rites> {
        let world = registry::hold(self.world)?;
        world.observations.hold(self.observation)?.rites()
    }
}

impl Drop for ObservationRef {
    fn drop(&mut self) {
        if let Some(world) = registry::hold(self.world) {
            end(&world, self.observation);
        }
    }
}

// The teardown's hold is covered by a strong reference of its own, so whichever of it and the
// spawner lets go last removes the observation.
pub(crate) fn observe<R>(observer: Observer, with: impl FnOnce(&Observation) -> R) -> Option<R> {
    let world = registry::pin(observer.world, Admission::Teardown)?;
    let local = observer.observation;
    world.observations.acquire(local).ok()?;
    let done = world
        .observations
        .hold(local)
        .map(|observation| with(&observation));
    end(&world, local);
    done
}

// A process handle's reference goes; the last one removes the observation.
pub(crate) fn release(world: &World, local: Local<Observation>) {
    end(world, local);
}

// How `Wait` reports an ending: its kind and its detail.
pub(crate) const fn ending(status: Status) -> (u64, u64) {
    match status {
        Status::Exited(code) => (native_abi::wait::EXITED, code),
        Status::Faulted(vector) => (native_abi::wait::FAULTED, vector as u64),
        Status::Killed => (native_abi::wait::KILLED, 0),
    }
}

fn end(world: &World, local: Local<Observation>) {
    if let Err(Removal::Borrowed) = world.observations.destroy(local) {
        panic!("an observation's last reference went while a hold borrowed it");
    }
}
