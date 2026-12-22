use native_abi::message;
use native_abi::ring::{Completion, Opcode, Submission, status};
use net_core::stack::{FRAME_BYTES, Frame};
use witness_rt::Data;

use crate::boot_program::{Failure, Session};
use crate::packet::offer_room;

// What a machine waits for: its own event, and as it has them its world's channel and its world's
// log.
pub(super) struct Awaited {
    pub(super) event: u64,
    pub(super) channel: Option<u64>,
    // The log, how far this machine is done with it, and the kernel's position it saw last.
    pub(super) log: Option<(u64, u64, u64)>,
}

#[derive(Default)]
pub(super) struct Found {
    pub(super) event: Option<u64>,
    pub(super) frame: Option<usize>,
    // The world has closed its end, and every frame before that was taken.
    pub(super) is_closed: bool,
    pub(super) log: Option<Completion>,
}

const VACANT: Completion = Completion {
    token: 0,
    status: 0,
    value: 0,
    extra: 0,
};

// Everything that is there within `patience` nanoseconds, once anything is. Nothing stays pending on
// the ring, so any other request can follow, and what comes later is found by the next call.
pub(super) fn wait(
    session: &mut Session,
    data: &mut Data,
    awaited: &Awaited,
    patience: Option<u64>,
    frame: &mut Frame,
) -> Result<Found, Failure> {
    let limit = match patience {
        // Completes at once, which only looks at the others.
        Some(0) => Submission::simple(Opcode::Echo, 0, 0),
        Some(nanoseconds) => Submission::simple(Opcode::Timer, 0, nanoseconds),
        None => Submission::simple(Opcode::EventRead, 0, awaited.event),
    };
    let mut requests = [
        Submission::simple(Opcode::EventRead, 0, awaited.event),
        limit,
        limit,
        limit,
    ];
    let mut count = 2;
    let mut channel_at = None;
    if let Some(channel) = awaited.channel {
        offer_room::<FRAME_BYTES, 0>(data);
        requests[count] = Submission::about(Opcode::ChannelRead, 0, channel, 0);
        channel_at = Some(count);
        count += 1;
    }
    let mut log_at = None;
    if let Some((log, done, seen)) = awaited.log {
        requests[count] = Submission {
            second: seen,
            ..Submission::about(Opcode::LogAdvance, 0, log, done)
        };
        log_at = Some(count);
        count += 1;
    }
    let first = session.publish(&requests[..count])?;
    session.enter_and_wait(first);
    let cancels: [_; 4] = core::array::from_fn(|index| {
        Submission::simple(
            Opcode::Cancel,
            0,
            u64::from(first.wrapping_add(index as u32)),
        )
    });
    session.publish(&cancels[..count])?;
    session.enter_and_wait(first);
    let mut answers = [VACANT; 8];
    let answers = &mut answers[..2 * count];
    session.collect(first, answers)?;
    let answer = |index: usize| {
        answers
            .iter()
            .find(|answer| answer.token.wrapping_sub(first) as usize == index)
            .filter(|answer| answer.status != status::CANCELLED)
    };
    let mut found = Found::default();
    if let Some(event) = answer(0) {
        found.event = Some(accept(Opcode::EventRead, event)?);
    }
    match channel_at.and_then(answer) {
        None => {}
        Some(read) if read.status == status::PEER_CLOSED => found.is_closed = true,
        Some(read) => {
            let length = accept(Opcode::ChannelRead, read)? as usize;
            let bytes = frame.get_mut(..length).ok_or(Failure::Child)?;
            data.read(message::BYTES_AT, bytes);
            found.frame = Some(length);
        }
    }
    found.log = log_at.and_then(answer).copied();
    Ok(found)
}

const fn accept(opcode: Opcode, answer: &Completion) -> Result<u64, Failure> {
    match answer.status {
        status::OK => Ok(answer.value),
        code => Err(Failure::Refused(opcode, code)),
    }
}
