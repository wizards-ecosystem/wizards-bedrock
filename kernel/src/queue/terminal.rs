use core::sync::atomic::Ordering;

use native_abi::Rights;
use native_abi::ring::{Completion, Submission, status};

use super::{PendingKind, Process, Queue, QueueRef, answer, refuse, unresolved};
use crate::input;
use crate::object::ObjectRef;

impl QueueRef {
    pub(crate) fn input_ready(self) {
        if let Some(queue) = self.hold() {
            queue.readied.fetch_add(1, Ordering::Release);
            queue.waiters.wake_from_outside();
        }
    }
}

impl Queue {
    pub(super) fn read_input(
        &self,
        process: Process<'_, '_>,
        submission: Submission,
    ) -> Option<Completion> {
        let token = submission.token;
        match process.table.resolve(process.context, submission.handle) {
            Ok((ObjectRef::Input, rights))
                if rights.contains(Rights::READ) && !rights.contains(Rights::TRANSFER) => {}
            Ok((ObjectRef::Input, _)) => return Some(refuse(token, status::DENIED)),
            Ok(_) => return Some(refuse(token, status::BAD_HANDLE)),
            Err(error) => return Some(refuse(token, unresolved(error))),
        }
        if !input::listen(process.here) {
            return Some(refuse(token, status::DEAD));
        }
        if let Some(answer) = consume(process.here, token) {
            return Some(answer);
        }
        let inserted = self
            .pending
            .lock_leaf()
            .insert(token, PendingKind::ReadInput);
        if inserted.is_none() {
            return Some(refuse(token, status::NO_ROOM));
        }
        if input::ready(process.here) {
            process.here.input_ready();
        }
        None
    }
}

pub(super) fn consume(here: QueueRef, token: u32) -> Option<Completion> {
    match input::read_text(here) {
        Ok(Some(character)) => Some(answer(token, u64::from(character))),
        Ok(None) => None,
        Err(()) => Some(refuse(token, status::DEAD)),
    }
}
