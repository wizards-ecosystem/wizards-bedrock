use core::sync::atomic::Ordering;

use world_tree::{ProcessStep, Progress, WorldState};

use super::observation::observe;
use super::{Process, ProcessRef, status_of};
use crate::thread::ThreadContext;
use crate::trace::{self, Kind};
use crate::world::{World, registry};
use crate::{info, warn};

// A world's node takes sixteen bits above a process's place, and how it ended goes above both.
const ENDING_SHIFT: u32 = 48;

pub(super) fn finish(here: ProcessRef, context: &mut ThreadContext) -> bool {
    let Some((world, process)) = here.hold() else {
        return true;
    };
    loop {
        let step = process.life.lock_leaf().step;
        let progress = match step {
            ProcessStep::Exit => {
                crate::virtio_pci::driver::BLOCK.stop_process(here);
                crate::virtio_pci::driver::NETWORK.stop_process(here);
                crate::e1000e::stop_process(here);
                crate::nvme_driver::stop_process(here);
                exit(here, &world, &process)
            }
            ProcessStep::Quiesce => quiesce(&process),
            ProcessStep::AbandonQueue => abandon(&process),
            ProcessStep::DrainTable => drain(&world, &process),
            ProcessStep::ClearSpace => clear(context, &world, &process),
            ProcessStep::ReleaseRecords => release(&process),
            ProcessStep::Released => break,
        };
        if progress == Progress::Pending {
            return false;
        }
        process.life.lock_leaf().step = step.next(progress);
    }
    #[cfg(feature = "selftest")]
    let rites = (process.observer, process.life.lock_leaf().rites);
    drop(process);
    if !here.destroy() {
        return false;
    }
    #[cfg(feature = "selftest")]
    if let (observer, Some(rites)) = rites {
        observe(observer, |observation| {
            observation.keep_rites(rites);
        });
    }
    true
}

// P0: the status is fixed once, then written where the spawner observes it.
fn exit(here: ProcessRef, world: &World, process: &Process) -> Progress {
    let status = {
        let mut life = process.life.lock_leaf();
        let status = status_of(life.ending);
        match life.state.exit(status) {
            Ok(exited) => life.state = exited,
            Err(_) => return Progress::Done,
        }
        status
    };
    let (kind, detail) = super::observation::ending(status);
    trace::record(
        Kind::ProcessEnded,
        here.traced() | kind << ENDING_SHIFT,
        detail,
    );
    if let Some(recording) = world.recording() {
        recording.end(kind, detail);
    }
    // Answered once the pin is gone, so no queue is posted to with interrupts off.
    let waiters = observe(process.observer, |observation| observation.record(status)).flatten();
    for waiter in waiters.into_iter().flatten().flatten() {
        waiter
            .queue
            .complete_wait(waiter.pending, waiter.id, kind, detail);
    }
    Progress::Done
}

// P1: every thread is dead, off its processor and unbound, so nothing runs on the space or a
// stack.
fn quiesce(process: &Process) -> Progress {
    if process.life.lock_leaf().threads == 0 {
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

// P3: the registered buffers, the table and every reference its entries hold go back. In a dying
// world only once its objects are mapped nowhere else, so no peer hears it close before that.
fn drain(world: &World, process: &Process) -> Progress {
    if !world.unshared.load(Ordering::Acquire)
        && registry::state(world.node()) != Some(WorldState::Live)
    {
        return Progress::Pending;
    }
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

// P4: the space is taken out of the process, cleared by record and reclaimed, every thread's
// binding already given back; a refusal puts it back. An owner's revocation can have it out for a
// moment.
fn clear(context: &mut ThreadContext, world: &World, process: &Process) -> Progress {
    let Some(permit) = world.mapping_read(context) else {
        return Progress::Pending;
    };
    let Some(mut space) = process.take_space(&permit) else {
        return if process.space.lock_leaf().out {
            Progress::Pending
        } else {
            Progress::Done
        };
    };
    space.clear(context, world);
    match space.address().reclaim(None) {
        Ok(_) => {
            process.settle(context, &permit, None);
            Progress::Done
        }
        Err(failure) => {
            warn!(
                "process: table cleanup refused: {}; retrying",
                failure.reason
            );
            process.settle(context, &permit, Some(space));
            Progress::Pending
        }
    }
}

// P5: the process is released and its ending becomes a boot record, once.
fn release(process: &Process) -> Progress {
    let ending = {
        let mut life = process.life.lock_leaf();
        if let Ok(released) = life.state.release() {
            life.state = released;
        }
        life.ending
    };
    if let Some(ending) = ending {
        info!("{ending}");
    }
    Progress::Done
}
