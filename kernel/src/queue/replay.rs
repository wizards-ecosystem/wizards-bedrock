use native_abi::limits::MESSAGE_BYTES;
use native_abi::message::{BYTES_AT, DELIVERED, FLAGS_AT};
use native_abi::ring::status;

use super::call::Unanswered;
use super::channel::{Room, describe};
use super::{Buffer, Queue};
use crate::arena::Local;
use crate::channel::Endpoint;
use crate::world::Recording;
use crate::world::recording::{Replaying, Supplied};

// Its caller sleeps on the stack of a call that also builds its answer.
const CHUNK: usize = 256;

impl Queue {
    pub(super) fn replay(&self) -> Option<Replaying> {
        self.recording.and_then(Recording::replaying)
    }

    // The replay whose log stands for the other end of this endpoint.
    pub(super) fn outside(&self, endpoint: Local<Endpoint>) -> Option<Replaying> {
        self.replay()
            .filter(|replay| replay.outside() == Some(endpoint))
    }

    pub(super) fn commit(&self) {
        if let Some(recording) = self.recording {
            recording.commit();
        }
    }

    pub(super) fn may_sleep(&self) -> bool {
        self.recording.is_none_or(Recording::may_sleep)
    }

    pub(super) fn may_send(&self) -> bool {
        self.recording.is_none_or(Recording::may_send)
    }
}

// A message longer than the room its reader declared is one no kernel delivered.
pub(super) fn copy_in(
    replay: Replaying,
    supplied: Supplied,
    room: Room,
    (buffer, at): (&Buffer<'_>, u64),
) -> bool {
    let is_whole = supplied.bytes <= usize::from(room.bytes)
        && supplied.bytes <= MESSAGE_BYTES as usize
        && usize::try_from(at).is_ok_and(|start| {
            let mut chunk = [0; CHUNK];
            (0..supplied.bytes).step_by(CHUNK).all(|done| {
                let run = &mut chunk[..CHUNK.min(supplied.bytes - done)];
                replay.message(done, run) && buffer.write(start + BYTES_AT + done, run)
            })
        });
    if !is_whole {
        replay.reject();
    }
    is_whole
}

// The outcome of a call the log answered, left in the caller's descriptor.
pub(super) fn answer_call(
    replay: Replaying,
    supplied: Supplied,
    room: Room,
    (buffer, at): (&Buffer<'_>, u64),
) -> u32 {
    let flags_at = usize::try_from(at)
        .ok()
        .and_then(|at| at.checked_add(FLAGS_AT));
    match (supplied.status, flags_at) {
        (status::OK, _) => {
            if copy_in(replay, supplied, room, (buffer, at)) {
                describe(buffer, at, supplied.bytes, &[], 0);
            }
        }
        (status::TIMED_OUT, Some(flags_at)) => {
            buffer.write(flags_at, &(supplied.flags & DELIVERED).to_le_bytes());
        }
        _ => {}
    }
    supplied.status
}

// Only the caller, which was outside, knew whether the reply still had someone to reach.
pub(super) fn replied(replay: Replaying) -> Result<(), Unanswered> {
    match replay.replied() {
        Some(status::OK) => Ok(()),
        Some(status::PEER_CLOSED) => Err(Unanswered::Gone),
        Some(status::TOO_SMALL) => Err(Unanswered::TooSmall(Room {
            bytes: 0,
            handles: 0,
        })),
        _ => Err(Unanswered::Denied),
    }
}
