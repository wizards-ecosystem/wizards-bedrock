mod observation;
mod teardown;

use boot_record::{Exit, Record};
use world_tree::{NodeRef, ProcessState, ProcessStep, Progress, Status};
use wost::arch::current::task::Released;
use wost::mm::pool::Earmark;
use wost::mm::slab::{Hold, Refusal, Removal};
use wost::sync::{Leaf, SpinLock};

use crate::arena::Local;
use crate::handle::TableRef;
use crate::queue::QueueRef;
use crate::thread::{self, SpaceAuthority, SpawnError, Start, ThreadContext, ThreadRef, Unbinding};
use crate::user::Launch;
use crate::world::{World, registry};

#[cfg(feature = "selftest")]
pub(crate) use observation::Rites;
pub(crate) use observation::{Observation, ObservationRef, Observer};
pub(crate) use teardown::step;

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
    // Threads whose binding the reaper has not yet taken back; the teardown runs at zero.
    threads: u32,
    // Taken while the table and ring still live; observable only once the record is gone.
    #[cfg(feature = "selftest")]
    rites: Option<Rites>,
}

#[derive(Debug)]
pub(crate) struct Process {
    launch: Launch,
    observer: Observer,
    objects: Objects,
    life: SpinLock<Leaf, Life>,
    // The address space and everything mapped in it, until the teardown clears it.
    space: SpinLock<Leaf, Option<crate::space::Space>>,
}

impl Process {
    fn new(launch: Launch, observer: Observer, objects: Objects) -> Self {
        Self {
            launch,
            observer,
            objects,
            life: SpinLock::new(Life {
                state: ProcessState::Running,
                step: ProcessStep::Exit,
                ending: None,
                threads: 0,
                #[cfg(feature = "selftest")]
                rites: None,
            }),
            space: SpinLock::new(None),
        }
    }

    pub(crate) const fn launch(&self) -> Launch {
        self.launch
    }

    pub(crate) const fn objects(&self) -> &Objects {
        &self.objects
    }

    // The first thread is bound and its space installed: from here the teardown owns both.
    pub(crate) fn commit(&self, space: crate::space::Space) {
        self.life.lock_leaf().threads = 1;
        let mut held = self.space.lock_leaf();
        assert!(held.is_none(), "a process was given a second address space");
        *held = Some(space);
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
    // `None` while another thread's operation has it.
    pub(crate) fn with_space<R>(
        &self,
        operate: impl FnOnce(&mut crate::space::Space) -> R,
    ) -> Option<R> {
        let mut space = self.space.lock_leaf().take()?;
        let result = operate(&mut space);
        let mut held = self.space.lock_leaf();
        assert!(held.is_none(), "a process was given a second address space");
        *held = Some(space);
        Some(result)
    }

    // A thread's binding goes back to the space; refused while the space is out.
    pub(crate) fn give_back(&self, released: Released) -> Result<(), Released> {
        match self.space.lock_leaf().as_mut() {
            Some(space) => space.address().unbind(released),
            None => Err(released),
        }
    }

    pub(crate) fn record_ending(&self, ending: Record) {
        let mut life = self.life.lock_leaf();
        if life.ending.is_none() {
            life.ending = Some(ending);
        }
    }
}

// Names a process by its world and its place in that world's arena.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct ProcessRef {
    world: NodeRef,
    process: Local<Process>,
}

impl ProcessRef {
    pub(crate) fn create(
        earmark: &mut Earmark,
        world_ref: NodeRef,
        world: &World,
        launch: Launch,
        observer: Observer,
        objects: Objects,
    ) -> Self {
        let process = world
            .processes
            .insert(earmark, || Process::new(launch, observer, objects));
        Self {
            world: world_ref,
            process,
        }
    }

    pub(crate) const fn world(self) -> NodeRef {
        self.world
    }

    pub(crate) fn hold(self) -> Option<(Hold<World>, Hold<Process>)> {
        let world = registry::hold(self.world)?;
        let process = world.processes.hold(self.process)?;
        Some((world, process))
    }

    // A thread of this process from a start its space admits, bound to the space and charged to
    // the world's threads limit.
    pub(crate) fn spawn_thread(
        self,
        context: &mut ThreadContext,
        start: Start,
    ) -> Result<(), ThreadRefusal> {
        let (world, process) = self.hold().ok_or(ThreadRefusal::Ended)?;
        let binding = process
            .with_space(|space| {
                if !space.admits_thread(&world, start.entry, start.stack) {
                    return Err(ThreadRefusal::Denied);
                }
                space.address().bind().map_err(|_| ThreadRefusal::Denied)
            })
            .ok_or(ThreadRefusal::Busy)??
            .with_counter(world.counter());
        drop(world);
        let spawned = thread::spawn_in_space(
            context,
            "thread",
            crate::user::begin,
            binding,
            (self, Some(start)),
            || process.join(),
        );
        let Err(failure) = spawned else {
            return Ok(());
        };
        // The space is out only for another thread's bounded operation.
        if let SpaceAuthority::Released(mut released) = failure.authority {
            while let Err(unreturned) = process.give_back(released) {
                released = unreturned;
                thread::yield_now(context);
            }
        }
        Err(match failure.reason {
            SpawnError::Limit => ThreadRefusal::Limit,
            SpawnError::Memory(_) | SpawnError::Stack(_) => ThreadRefusal::NoMemory,
            SpawnError::Arrangement => ThreadRefusal::Ended,
            SpawnError::Unavailable | SpawnError::Task(_) => ThreadRefusal::Denied,
        })
    }

    pub(crate) fn is_ending(self) -> bool {
        self.hold()
            .is_none_or(|(_, process)| process.life.lock_leaf().ending.is_some())
    }

    // The reaper's step for one exited thread: its binding goes back, and the last thread's leaving
    // runs the teardown, with its own `ThreadExit` status unless something ended the process first.
    // `false` while that must wait.
    pub(crate) fn depart(self, context: &mut ThreadContext, exited: ThreadRef) -> bool {
        let Some((_, process)) = self.hold() else {
            return true;
        };
        match thread::unbind(exited, |released| process.give_back(released)) {
            Unbinding::Waiting => return false,
            Unbinding::Already => {}
            Unbinding::Done => {
                let mut life = process.life.lock_leaf();
                life.threads -= 1;
                if life.threads == 0
                    && life.ending.is_none()
                    && let Some(status) = thread::exit_status(exited)
                {
                    life.ending = Some(Record::Exit(Exit { status }));
                }
            }
        }
        if process.life.lock_leaf().threads > 0 {
            return true;
        }
        drop(process);
        loop {
            match step(self, context) {
                Progress::Done if self.hold().is_none() => return true,
                Progress::Done => {}
                Progress::Pending => return false,
            }
        }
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
