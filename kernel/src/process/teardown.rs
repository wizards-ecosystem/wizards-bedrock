use world_tree::{ProcessStep, Progress};
use wost::arch::current::paging::ReclaimError;
use wost::arch::current::task;

use super::observation::observe;
use super::{Authority, Process, ProcessRef, Space, status_of};
use crate::thread::ThreadContext;
use crate::world::World;
use crate::{info, thread, warn};

#[derive(Debug)]
enum ReclaimRefusal {
    TaskRelease,
    Tables(ReclaimError),
}

// One step of the process teardown; `Pending` leaves the process for the reaper's next round.
pub(crate) fn step(here: ProcessRef, context: &mut ThreadContext) -> Progress {
    let Some((world, process)) = here.hold() else {
        return Progress::Done;
    };
    let step = process.life.lock_leaf().step;
    let progress = match step {
        ProcessStep::Exit => exit(&process),
        ProcessStep::Quiesce => quiesce(&process),
        ProcessStep::AbandonQueue => abandon(&process),
        ProcessStep::DrainTable => drain(&world, &process),
        ProcessStep::ClearSpace => clear(context, &world, &process),
        ProcessStep::ReleaseRecords => release(&process),
        ProcessStep::Released => Progress::Done,
    };
    let finished = {
        let mut life = process.life.lock_leaf();
        life.step = life.step.next(progress);
        life.step == ProcessStep::Released
    };
    if !finished {
        return Progress::Pending;
    }
    #[cfg(feature = "selftest")]
    let rites = (process.observer, process.life.lock_leaf().rites);
    drop(process);
    if !here.destroy() {
        return Progress::Pending;
    }
    #[cfg(feature = "selftest")]
    if let (observer, Some(rites)) = rites {
        observe(observer, |observation| {
            observation.keep_rites(rites);
        });
    }
    Progress::Done
}

// P0: the status is fixed once, then written where the spawner observes it.
fn exit(process: &Process) -> Progress {
    let status = {
        let mut life = process.life.lock_leaf();
        let status = status_of(life.ending);
        match life.state.exit(status) {
            Ok(exited) => life.state = exited,
            Err(_) => return Progress::Done,
        }
        status
    };
    observe(process.observer, |observation| {
        observation.record(status);
    });
    Progress::Done
}

// P1: the thread is dead and off its processor, so nothing runs on its space or stack.
fn quiesce(process: &Process) -> Progress {
    let thread = process.life.lock_leaf().thread;
    if thread.is_none_or(thread::is_off_cpu) {
        Progress::Done
    } else {
        Progress::Pending
    }
}

// P2: every queued operation ends with `CANCELLED`; a running one finishes first.
fn abandon(process: &Process) -> Progress {
    let ring = process.objects.ring;
    let quiet = ring.hold().is_none_or(|queue| {
        queue.abandon(ring);
        queue.is_quiet()
    });
    if quiet {
        Progress::Done
    } else {
        Progress::Pending
    }
}

// P3: the registered buffers, the table and every reference its entries hold go back.
fn drain(world: &World, process: &Process) -> Progress {
    #[cfg(feature = "selftest")]
    keep_rites(process);
    if let Some(queue) = process.objects.ring.hold() {
        queue.unregister(world);
    }
    if process.objects.destroy() {
        Progress::Done
    } else {
        Progress::Pending
    }
}

#[cfg(feature = "selftest")]
fn keep_rites(process: &Process) {
    if process.life.lock_leaf().rites.is_some() {
        return;
    }
    let handles = process
        .objects
        .table
        .hold()
        .map_or(0, |(_, table)| table.live());
    let served = process
        .objects
        .ring
        .hold()
        .map_or(0, |ring| ring.served_count());
    let mut life = process.life.lock_leaf();
    life.rites = Some(super::Rites {
        handles,
        served,
        ending: life.ending,
    });
}

// P4: the space is taken out of the process, cleared by record and reclaimed; a refusal puts it
// back.
fn clear(context: &mut ThreadContext, world: &World, process: &Process) -> Progress {
    let Some(mut space) = process.space.lock_leaf().take() else {
        return Progress::Done;
    };
    match reclaim(context, world, &mut space) {
        Ok(()) => {
            drop(space);
            Progress::Done
        }
        Err(refusal) => {
            match refusal {
                ReclaimRefusal::TaskRelease => warn!("process: task release refused; retrying"),
                ReclaimRefusal::Tables(reason) => {
                    warn!("process: table cleanup refused: {reason}; retrying");
                }
            }
            *process.space.lock_leaf() = Some(space);
            Progress::Pending
        }
    }
}

fn reclaim(
    context: &mut ThreadContext,
    world: &World,
    space: &mut Space,
) -> Result<(), ReclaimRefusal> {
    let Some(authority) = space.authority.take() else {
        panic!("a committed process always owns address-space authority");
    };
    space.authority = match authority {
        Authority::Released(released) => Some(Authority::Released(released)),
        Authority::Bound(bound) => match task::release_address_space(bound) {
            Ok(released) => Some(Authority::Released(released)),
            Err(bound) => {
                space.authority = Some(Authority::Bound(bound));
                return Err(ReclaimRefusal::TaskRelease);
            }
        },
    };
    space.space.clear(context, world);
    let Some(Authority::Released(released)) = space.authority.take() else {
        panic!("task release was established above");
    };
    if let Err(failure) = space.space.address().reclaim(Some(released)) {
        let reason = failure.reason;
        let Some(released) = failure.released else {
            panic!("process cleanup lost its retry authority: {reason}");
        };
        space.authority = Some(Authority::Released(released));
        return Err(ReclaimRefusal::Tables(reason));
    }
    Ok(())
}

// P5: the process is released and its ending becomes a boot record, once; the reaper then frees
// the thread.
fn release(process: &Process) -> Progress {
    let ending = {
        let mut life = process.life.lock_leaf();
        if let Ok(released) = life.state.release() {
            life.state = released;
        }
        life.thread = None;
        life.ending
    };
    if let Some(ending) = ending {
        info!("{ending}");
    }
    Progress::Done
}
