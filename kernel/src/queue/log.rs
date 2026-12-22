use core::sync::atomic::Ordering;

use native_abi::Rights;
use native_abi::ring::{Completion, Submission, status};

use super::{Local, PendingKind, Process, Queue, QueueRef, answer, refuse, unresolved, world};
use crate::object::ObjectRef;
use crate::world::recording::{self, Held, Log};

// The root's position in `argument` and the last position of the kernel it saw in `second`. The root
// reads a recording and writes what a replay reads.
pub(super) fn advance(
    queue: &Queue,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Option<Completion> {
    let token = submission.token;
    let after = submission.second;
    let (local, log) = match resolve(&mut process, submission.handle) {
        Ok(named) => named,
        Err(code) => return Some(refuse(token, code)),
    };
    if !log.acknowledge(submission.argument) {
        return Some(refuse(token, status::DENIED));
    }
    // Read under the lock `log_advanced` takes after the log moves, so one of the two sees the other.
    let mut pending = queue.pending.lock_leaf();
    match log.advanced(after) {
        Some(Ok(position)) => return Some(answer(token, position)),
        Some(Err(_)) => return Some(ended(token, &log)),
        None => {}
    }
    let kind = PendingKind::LogAdvance {
        log: local,
        after,
        ready: false,
    };
    match pending.insert(token, kind) {
        Some(_) => None,
        None => Some(refuse(token, status::NO_ROOM)),
    }
}

fn resolve(process: &mut Process<'_, '_>, handle: u64) -> Result<(Local<Log>, Held), u32> {
    let local = match process.table.resolve(process.context, handle) {
        Ok((ObjectRef::Log(local), rights)) if rights.contains(Rights::WRITE) => local,
        Ok(_) => return Err(status::DENIED),
        Err(error) => return Err(unresolved(error)),
    };
    let log = recording::hold(process.here.world, local).ok_or(status::DEAD)?;
    Ok((local, log))
}

// What the root handed over is all there will be, and the world goes on live after it with the peer
// of the endpoint `second` names. Completes with the position where the world's own records start.
pub(super) fn take_over(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let second = submission.second;
    let claimed = resolve(&mut process, submission.handle)
        .and_then(|(_, log)| log.claim(second != 0).map(|outside| (log, outside)));
    let (log, outside) = match claimed {
        Ok(claimed) => claimed,
        Err(code) => return refuse(token, code),
    };
    let connected = match outside {
        None => Ok(()),
        Some((endpoint, rights)) => {
            world::give(&mut process, (second, rights), |context, owner, from| {
                log.connect(context, owner, from, endpoint)
            })
        }
    };
    match connected {
        Ok(()) => answer(token, log.finish()),
        Err(code) => {
            log.unclaim();
            refuse(token, code)
        }
    }
}

pub(super) fn serve(
    process: Process<'_, '_>,
    token: u32,
    local: Local<Log>,
    after: u64,
) -> Completion {
    let Some(log) = recording::hold(process.here.world, local) else {
        return refuse(token, status::DEAD);
    };
    match log.advanced(after) {
        Some(Ok(position)) => answer(token, position),
        Some(Err(_)) | None => ended(token, &log),
    }
}

fn ended(token: u32, log: &Log) -> Completion {
    let (value, extra) = log.verdict();
    Completion {
        value,
        extra,
        ..refuse(token, status::DEAD)
    }
}

impl QueueRef {
    // The log's writer moved or ended; the reader learns it at its next ring wait.
    pub(crate) fn log_advanced(self, moved: Local<Log>, state: &Log) {
        let Some(queue) = self.hold() else {
            return;
        };
        let mut reading = false;
        for entry in queue.pending.lock_leaf().slots.iter_mut().flatten() {
            // The reader may have seen this move already and be waiting for the next.
            if let PendingKind::LogAdvance { log, after, ready } = &mut entry.kind
                && *log == moved
                && state.advanced(*after).is_some()
            {
                *ready = true;
                reading = true;
            }
        }
        if reading {
            queue.readied.fetch_add(1, Ordering::Release);
            queue.waiters.wake_from_outside();
        }
    }
}
