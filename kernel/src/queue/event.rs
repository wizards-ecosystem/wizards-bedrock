use core::sync::atomic::Ordering;

use native_abi::Rights;
use native_abi::ring::{Completion, Submission, status};

use super::{PendingKind, Process, Queue, QueueRef, answer, refuse, unresolved};
use crate::object::ObjectRef;
use crate::policy::Allowed;
use crate::process::ProcessRef;
use crate::thread::{self, ThreadContext};

const RIGHTS: Rights = Rights::DUPLICATE
    .union(Rights::TRANSFER)
    .union(Rights::WRITE);

pub(super) fn open(process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let Some(caller) = thread::current_process() else {
        return refuse(token, status::DEAD);
    };
    let Ok(reservation) = process.table_ref.reserve_slot() else {
        return refuse(token, status::NO_HANDLE_SLOT);
    };
    match reservation.install(
        process.context,
        ObjectRef::Event(caller),
        Allowed::minted(RIGHTS),
    ) {
        Ok(handle) => answer(token, handle),
        Err(_) => refuse(token, status::BAD_HANDLE),
    }
}

pub(super) fn read(queue: &Queue, submission: Submission) -> Option<Completion> {
    let token = submission.token;
    let after = submission.argument;
    let Some((_world, process)) = thread::current_process().and_then(ProcessRef::hold) else {
        return Some(refuse(token, status::DEAD));
    };
    // Counted under the lock `event_advanced` takes after an advance, so one of the two sees the
    // other even while another thread already sleeps on the ring.
    let mut pending = queue.pending.lock_leaf();
    let seen = process.event_count();
    if seen != after {
        return Some(answer(token, seen));
    }
    if seen == ProcessRef::LAST_EVENT {
        return Some(refuse(token, status::LIMIT));
    }
    match pending.insert(token, PendingKind::EventRead { after }) {
        Some(_) => None,
        None => Some(refuse(token, status::NO_ROOM)),
    }
}

pub(crate) fn raise(context: &mut ThreadContext, handle: u64) -> Result<u64, u32> {
    let (_world, process) = thread::current_process()
        .and_then(ProcessRef::hold)
        .ok_or(status::DEAD)?;
    let (_, table) = process.objects().table.hold().ok_or(status::DEAD)?;
    match table.resolve(context, handle) {
        Ok((ObjectRef::Event(target), rights)) if rights.contains(Rights::WRITE) => {
            target.event_raise().map(|()| 0)
        }
        Ok(_) => Err(status::DENIED),
        Err(error) => Err(unresolved(error)),
    }
}

impl QueueRef {
    // The process's event count moved; its pending reads complete at the next ring wait.
    pub(crate) fn event_advanced(self) {
        let Some(queue) = self.hold() else {
            return;
        };
        let reading = queue
            .pending
            .lock_leaf()
            .slots
            .iter()
            .flatten()
            .any(|entry| matches!(entry.kind, PendingKind::EventRead { .. }));
        if reading {
            queue.readied.fetch_add(1, Ordering::Release);
            queue.waiters.wake_from_outside();
        }
    }
}
