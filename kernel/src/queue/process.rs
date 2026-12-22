use core::sync::atomic::Ordering;

use native_abi::Rights;
use native_abi::ring::{Completion, Submission, status};
use native_abi::spawn::{BYTES, VERSION, offset};

use super::{Pending, PendingKind, Process, Queue, QueueRef, answer, refuse, unresolved};
use crate::channel::Peer;
use crate::object::ObjectRef;
use crate::policy::{Allowed, Site};
use crate::process::{self, Begin, SpawnRefusal as Refusal, Waiter, Watched};
use crate::space::{self, Absent};
use crate::world::registry;

pub(super) const PROCESS_RIGHTS: Rights = Rights::DUPLICATE
    .union(Rights::TRANSFER)
    .union(Rights::WAIT)
    .union(Rights::INSPECT);

// The descriptor is read once. The staged space and the bootstrap endpoint leave the caller's
// table together while the spawn runs and come back on a refusal; on success both are spent and
// the caller holds a process handle.
pub(super) fn spawn(queue: &Queue, process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let mut bytes = [0; BYTES];
    let bounds = Submission {
        length: BYTES as u32,
        ..submission
    };
    if !submission.at.is_multiple_of(8) || queue.read_data(&bounds, &mut bytes) != Some(BYTES) {
        return refuse(token, status::BAD_BUFFER);
    }
    let word =
        |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let double = |at: usize| u64::from(word(at)) | u64::from(word(at + 4)) << 32;
    if word(offset::VERSION) != VERSION || word(offset::FLAGS) != 0 {
        return refuse(token, status::DENIED);
    }
    let here = process.here.world;
    let target = match double(offset::WORLD) {
        0 => here,
        handle => match process.table.resolve(process.context, handle) {
            Ok((ObjectRef::World(node), rights))
                if rights.contains(Rights::SPAWN) && process.world.governs(node) =>
            {
                node
            }
            Ok(_) => return refuse(token, status::DENIED),
            Err(error) => return refuse(token, unresolved(error)),
        },
    };
    let (space_handle, bootstrap_handle) = (double(offset::SPACE), double(offset::BOOTSTRAP));
    let (staged, space_rights) = match process.table.resolve(process.context, space_handle) {
        Ok((ObjectRef::Space(staged), rights)) if rights.contains(Rights::MAP) => (staged, rights),
        Ok(_) => return refuse(token, status::DENIED),
        Err(error) => return refuse(token, unresolved(error)),
    };
    let (endpoint, endpoint_rights) = match process.table.resolve(process.context, bootstrap_handle)
    {
        Ok((ObjectRef::Endpoint(endpoint), rights)) => (endpoint, rights),
        Ok(_) => return refuse(token, status::DENIED),
        Err(error) => return refuse(token, unresolved(error)),
    };
    let Ok(reservation) = process.table_ref.reserve_slot() else {
        return refuse(token, status::NO_HANDLE_SLOT);
    };
    // A sibling's close or move since the resolves makes the take refuse.
    let moved = [
        (space_handle, space_rights),
        (bootstrap_handle, endpoint_rights),
    ];
    let mut taken = [None; 2];
    let asked = (process.world, Site::Spawn);
    if let Err(error) = process
        .table
        .take(process.context, asked, &moved, &mut taken)
    {
        return refuse(token, unresolved(error));
    }
    let Some((_, granted)) = taken[1] else {
        panic!("a take that succeeded left the bootstrap endpoint behind");
    };
    let world = process.world;
    let Some(permit) = world.mapping_read(process.context) else {
        process.table.restore(process.context, &moved);
        return refuse(token, status::DEAD);
    };
    let Some(held) = world.staged.hold(staged) else {
        process.table.restore(process.context, &moved);
        return refuse(token, status::BAD_HANDLE);
    };
    let mut seat = match held.take(&permit) {
        Ok(space) => Some(space),
        Err(absent) => {
            process.table.restore(process.context, &moved);
            return refuse(
                token,
                match absent {
                    Absent::Busy => status::BUSY,
                    Absent::Gone => status::DEAD,
                },
            );
        }
    };
    let begin = Begin {
        entry: double(offset::ENTRY),
        stack: double(offset::STACK_TOP),
        argument: double(offset::ARGUMENT),
        operand: double(offset::OPERAND),
    };
    let bootstrap = Peer {
        world: here,
        endpoint,
    };
    let spawned = process::spawn(
        process.context,
        (here, target),
        &permit,
        &mut seat,
        begin,
        (bootstrap, granted),
    );
    let observation = match spawned {
        Ok(observation) => {
            match seat {
                Some(copied) => held.put_back(&permit, copied),
                None => held.spent(&permit),
            }
            observation
        }
        Err(refusal) => {
            let Some(space) = seat else {
                panic!("a refused spawn kept the staged space");
            };
            held.put_back(&permit, space);
            process.table.restore(process.context, &moved);
            return refuse(token, refused(refusal));
        }
    };
    drop(held);
    process.table.erase(process.context, &moved);
    // The erased entry's reference was the staged space's; a copied space goes to the reaper.
    space::staged::release(world, staged);
    let handle = ObjectRef::Process(observation.into_handle());
    match reservation.install(process.context, handle, Allowed::minted(PROCESS_RIGHTS)) {
        Ok(handle) => answer(token, handle),
        Err(_) => {
            handle.release(world);
            refuse(token, status::BAD_HANDLE)
        }
    }
}

const fn refused(refusal: Refusal) -> u32 {
    match refusal {
        Refusal::Denied => status::DENIED,
        Refusal::NoMemory => status::NO_MEMORY,
        Refusal::NoQuota => status::NO_QUOTA,
        Refusal::NoAddress => status::NO_ADDRESS,
        Refusal::Dead => status::DEAD,
        Refusal::Busy => status::BUSY,
        Refusal::Limit => status::LIMIT,
    }
}

// Answers at once for a process that has ended; otherwise registers after its pending entry, under
// the lock its status is written under, so an ending after the check still answers it. A pending
// wait holds a reference of its own, which whoever settles the entry releases.
pub(super) fn wait(
    queue: &Queue,
    process: Process<'_, '_>,
    submission: Submission,
) -> Option<Completion> {
    let token = submission.token;
    let observation = match process.table.resolve(process.context, submission.handle) {
        Ok((ObjectRef::Process(observation), rights)) if rights.contains(Rights::WAIT) => {
            observation
        }
        Ok(_) => return Some(refuse(token, status::DENIED)),
        Err(error) => return Some(refuse(token, unresolved(error))),
    };
    let world = process.world;
    if world.observations.acquire(observation).is_err() {
        return Some(refuse(token, status::BAD_HANDLE));
    }
    if world.observations.acquire(observation).is_err() {
        process::release(world, observation);
        return Some(refuse(token, status::BAD_HANDLE));
    }
    let inserted = queue
        .pending
        .lock_leaf()
        .insert(token, PendingKind::Wait { observation });
    let Some((pending, entry)) = inserted else {
        process::release(world, observation);
        process::release(world, observation);
        return Some(refuse(token, status::NO_ROOM));
    };
    let waiter = Waiter {
        queue: process.here,
        pending,
        id: entry.id,
    };
    // A cancel that claimed the entry before the waiter was registered found nothing to take back.
    let watched = world.observations.hold(observation).map(|held| {
        let watched = held.watch(waiter);
        let unclaimed = queue.pending.lock_leaf().slots[pending]
            .as_ref()
            .is_some_and(|current| current.id == entry.id && !current.settling);
        if matches!(watched, Watched::Waiting) && !unclaimed {
            held.unwatch(process.here, entry.id);
        }
        watched
    });
    process::release(world, observation);
    if let Some(Watched::Waiting) = watched {
        return None;
    }
    // A cancel that claimed the entry first answered it and released its reference.
    let (index, claimed) = queue.begin_settlement(|current| current.id == entry.id)?;
    queue.unpark(index, claimed);
    process::release(world, observation);
    Some(match watched {
        Some(Watched::Ended(status)) => {
            let (kind, detail) = process::ending(status);
            Completion {
                extra: kind,
                ..answer(token, detail)
            }
        }
        Some(Watched::Full) => refuse(token, status::LIMIT),
        Some(Watched::Waiting) | None => refuse(token, status::BAD_HANDLE),
    })
}

impl QueueRef {
    // A process's ending answers a `Wait`; an entry cancelled since is skipped by its id.
    pub(crate) fn complete_wait(self, pending: usize, id: u64, kind: u64, detail: u64) {
        let Some(world) = registry::hold(self.world) else {
            return;
        };
        let Some(queue) = world.queues.hold(self.queue) else {
            return;
        };
        let Some((index, entry)) = queue.begin_settlement(|entry| {
            entry.id == id && matches!(entry.kind, PendingKind::Wait { .. })
        }) else {
            return;
        };
        assert!(index == pending, "a wait's pending entry moved");
        let PendingKind::Wait { observation } = entry.kind else {
            panic!("a wait's pending entry changed its kind");
        };
        let completion = Completion {
            token: entry.token,
            status: status::OK,
            value: detail,
            extra: kind,
        };
        queue.settle_with(index, entry, completion);
        queue.served.fetch_add(1, Ordering::Release);
        queue.waiters.wake_from_outside();
        process::release(&world, observation);
    }
}

impl Queue {
    // A wait that ended otherwise gives its observation slot and its reference back.
    pub(super) fn unwait(here: QueueRef, entry: Pending) {
        let PendingKind::Wait { observation } = entry.kind else {
            return;
        };
        let Some(world) = registry::hold(here.world) else {
            return;
        };
        if let Some(held) = world.observations.hold(observation) {
            held.unwatch(here, entry.id);
        }
        process::release(&world, observation);
    }
}
