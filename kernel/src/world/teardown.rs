use core::sync::atomic::Ordering;

use native_abi::metrics::Metrics;
use world_tree::{Admission, Limits, MAX_DEPTH, NodeRef, Path, Progress, WorldState, WorldStep};
use wost::arch::current::paging;
use wost::mm::pool::{self, ArenaId, Dissolved};

use super::tally::{self, Count};
use super::{Killer, WORDS, registry};
use crate::thread::ThreadContext;
use crate::trace::{self, Kind};
use crate::{memory, reaper, space, thread};

// Surrendered frames one dissolve call scrubs and credits.
const DISSOLVE_CHUNK: u32 = 512;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum KillRefusal {
    Dead,
    Root,
    Full,
}

pub(crate) fn kill(node: NodeRef) -> bool {
    condemn(node, None) == Ok(true)
}

pub(crate) fn kill_for(node: NodeRef, killer: Killer) -> Result<(), KillRefusal> {
    condemn(node, Some(killer)).map(|_| ())
}

// Live to Dying once, under the world's life lock so no child joins after; the winner submits it.
fn condemn(node: NodeRef, killer: Option<Killer>) -> Result<bool, KillRefusal> {
    let world = registry::pin(node, Admission::Live).ok_or(KillRefusal::Dead)?;
    if world.path.depth() == 0 {
        return Err(KillRefusal::Root);
    }
    if let Some(killer) = killer
        && !registry::enlist(node, killer)
    {
        return Err(KillRefusal::Full);
    }
    let killed = {
        let _life = world.life.lock_leaf();
        registry::mark_dying(node)
    };
    if killed {
        trace::record(Kind::WorldKilled, node.node.into(), 0);
        pool::condemn(world.arena);
    }
    drop(world);
    if killed {
        reaper::submit_world(node);
    }
    Ok(killed)
}

// The frames the world reserves and the frames it uses.
pub(crate) fn inspect(node: NodeRef) -> Option<(usize, usize)> {
    let world = registry::pin(node, Admission::Live)?;
    pool::usage(world.arena).map(|usage| (usage.reserved(), usage.used()))
}

// The counts are summed one processor at a time, so a world that runs meanwhile is no snapshot.
// Interrupts include those for other worlds' devices and timers, so only the root gets them.
pub(crate) fn metrics(node: NodeRef, reader: NodeRef) -> Option<Metrics> {
    let world = registry::pin(node, Admission::Live)?;
    let total = |count| tally::total(node, count);
    Some(Metrics {
        calls: total(Count::Calls),
        faults: total(Count::Faults),
        interrupts: (super::root() == Some(reader)).then(|| total(Count::Interrupts)),
        operations: total(Count::Operations),
        messages_sent: total(Count::MessagesSent),
        messages_received: total(Count::MessagesReceived),
        bytes_sent: total(Count::BytesSent),
        bytes_received: total(Count::BytesReceived),
        threads: world.threads.live(),
        processes: world.processes.live(),
    })
}

// One step of the world teardown; each waits only on its own threads, pins, or another world's
// space for the operation that has it out and the records it then takes down.
pub(crate) fn step(context: &mut ThreadContext, node: NodeRef, step: WorldStep) -> Progress {
    match step {
        WorldStep::Kill => kill_descendants(node),
        // The processes close their handles only once the mappings in other worlds are gone, so
        // those go before the world's endpoints close toward their peers.
        WorldStep::ExitProcesses => {
            thread::stop_world(node);
            crate::virtio_pci::driver::BLOCK.stop_world(node);
            crate::virtio_pci::driver::NETWORK.stop_world(node);
            crate::e1000e::stop_world(node);
            crate::nvme_driver::stop_world(node);
            crate::passthrough::stop_world(node);
            registry::hold(node).map_or(Progress::Done, |world| {
                let revoked = memory::revoke_all(context, &world);
                if revoked == Progress::Done {
                    world.unshared.store(true, Ordering::Release);
                }
                revoked
            })
        }
        WorldStep::Quiesce => quiesce(node),
        // Endpoints are destroyed at Detach, once no other world can pin them; their forwards are
        // unnamed here, while other worlds still can.
        WorldStep::DestroyObjects => {
            if let Some(world) = registry::hold(node) {
                crate::channel::unname_forwarded(&world);
            }
            Progress::Done
        }
        WorldStep::RevokeMappers => registry::hold(node).map_or(Progress::Done, |world| {
            // Descendants can still map a sealed initializer from this arena.
            let has_descendants = {
                let life = world.life.lock_leaf();
                (0..WORDS).any(|i| life.descendants.word(i) != 0)
            };
            if has_descendants {
                Progress::Pending
            } else {
                memory::end_all(context, &world)
            }
        }),
        // The staged spaces' records hold the world's objects, which the next step ends.
        WorldStep::ClearSpaces => registry::hold(node).map_or(Progress::Done, |world| {
            space::staged::end_all(context, &world)
        }),
        WorldStep::AbandonQueuesAndTables | WorldStep::Reclaim | WorldStep::Finished => {
            Progress::Done
        }
        WorldStep::ClosePins => {
            if registry::close(node) == 0 {
                Progress::Done
            } else {
                Progress::Pending
            }
        }
        WorldStep::Detach => detach(node),
        WorldStep::Dissolve => {
            let Some(remains) = registry::remains(node) else {
                panic!("world {} dissolved without its remains", node.node);
            };
            paging::recall_borrowed().wait(context);
            let progress = dissolve(&remains.path, remains.arena);
            if progress == Progress::Done {
                trace::record(Kind::WorldEnded, node.node.into(), 0);
                for killer in remains.killers.into_iter().flatten() {
                    killer.queue.complete_kill(killer.pending, killer.id);
                }
            }
            progress
        }
    }
}

// A dying set can only shrink. Capture each generation before releasing the life lock.
fn kill_descendants(node: NodeRef) -> Progress {
    let Some(world) = registry::hold(node) else {
        panic!("dying world {} lost its record", node.node);
    };
    let snapshot = world.life.lock_leaf().descendants;
    for group in 0..WORDS {
        if snapshot.word(group) == 0 {
            continue;
        }
        let mut members = [None; 64];
        {
            let life = world.life.lock_leaf();
            let mut bits = life.descendants.word(group);
            for member in &mut members {
                if bits == 0 {
                    break;
                }
                let index = group * 64 + bits.trailing_zeros() as usize;
                *member = Some(registry::occupant(index));
                bits &= bits - 1;
            }
        }
        for descendant in members.into_iter().map_while(core::convert::identity) {
            if !registry::unpublished(descendant) {
                kill(descendant);
            }
        }
    }
    Progress::Done
}

fn quiesce(node: NodeRef) -> Progress {
    let stopped = thread::stop_world(node);
    let released = registry::hold(node)
        .is_none_or(|world| world.processes.is_empty() && world.life.lock_leaf().spawns == 0);
    if stopped && released {
        Progress::Done
    } else {
        Progress::Pending
    }
}

// Leaves every ancestor's set before the nearest one still holding a set gets back this world's
// own slot and unspent budgets, so no set is fuller than its budget allows; each descendant returns
// its own share when it detaches.
fn detach(node: NodeRef) -> Progress {
    let retired = registry::retire(node, |world| {
        crate::channel::dissolve(world);
        for distance in 0..world.path.depth() {
            if let Some(ancestor) = world
                .path
                .nearest(distance)
                .and_then(|ancestor| registry::pin(ancestor, Admission::Teardown))
            {
                // The parent, which outlives this step; all that was charged here is gone.
                if distance == 0
                    && let Some(grant) = world.donation
                {
                    ancestor.code.credit(grant.code_pages);
                }
                let removed = ancestor.life.lock_leaf().descendants.remove(node.node);
                assert!(
                    removed.is_ok(),
                    "world {} was missing from an ancestor",
                    node.node
                );
            }
        }
        let unspent = world.life.lock_leaf().budgets;
        let share = Limits {
            descendants: unspent.descendants(),
            threads: unspent.threads(),
            handles: world.limits.handles,
        };
        super::create::credit_nearest(&world.path, share);
    });
    if !retired {
        return Progress::Pending;
    }
    registry::reclaim(node);
    Progress::Done
}

// Chunk by chunk, interrupts on between them; `Pending` only while no live heir could be pinned.
pub(super) fn dissolve(path: &Path, arena: ArenaId) -> Progress {
    loop {
        match dissolve_chunk(path, arena) {
            Some(Dissolved::Progress) => {}
            Some(Dissolved::Done) => return Progress::Done,
            None => return Progress::Pending,
        }
    }
}

// The heir is the nearest live ancestor, chosen again for every chunk.
fn dissolve_chunk(path: &Path, arena: ArenaId) -> Option<Dissolved> {
    let mut states = [WorldState::Free; MAX_DEPTH as usize];
    for (distance, state) in (0..path.depth()).zip(&mut states) {
        *state = path
            .nearest(distance)
            .and_then(registry::state)
            .unwrap_or(WorldState::Free);
    }
    let heir = path
        .heir(&states)
        .and_then(|heir| registry::pin(heir, Admission::Live))?;
    match pool::dissolve(arena, heir.arena, DISSOLVE_CHUNK) {
        Ok(dissolved) => Some(dissolved),
        Err(refused) => panic!("a dead world's arena refused to dissolve: {refused}"),
    }
}
