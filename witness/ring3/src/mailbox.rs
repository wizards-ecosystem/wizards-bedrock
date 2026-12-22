use native_abi::message;
use native_abi::ring::{Completion, Opcode, Submission, status};
use virtio::net::MAX_FRAME;
use witness_rt::Data;

use crate::boot_program::{Failure, Session};
use crate::packet::send_packet;

// The first byte of every message between the manager, a monitor and the network driver.
pub(super) const FRAME: u8 = 1;
pub(super) const CONSOLE: u8 = 2;
pub(super) const CHECKPOINT: u8 = 3;
pub(super) const POWERED_OFF: u8 = 4;

pub(super) const MAIL_BYTES: usize = 1 + MAX_FRAME;

#[derive(Clone, Copy)]
pub(super) enum Patience {
    Poll,
    For(u64),
    Endless,
    // Until the device under this grant sends a message, or some nanoseconds pass.
    Device(u64, Option<u64>),
}

// Answers false when the channel is full.
pub(super) fn send(
    session: &mut Session,
    data: &mut Data,
    to: u64,
    kind: u8,
    bytes: &[u8],
) -> Result<bool, Failure> {
    let mut mail = [0; MAIL_BYTES];
    mail[0] = kind;
    mail.get_mut(1..=bytes.len())
        .ok_or(Failure::Child)?
        .copy_from_slice(bytes);
    match send_packet(session, data, to, &mail[..=bytes.len()], &[]) {
        Ok(()) => Ok(true),
        Err(Failure::Refused(Opcode::ChannelWrite, status::FULL)) => Ok(false),
        Err(failure) => Err(failure),
    }
}

fn cancel(token: u32) -> Submission {
    Submission::simple(Opcode::Cancel, 0, token.into())
}

// Cancels the rest once one is done. Answers the first token and how many answers follow it.
fn wait_for_any<const N: usize>(
    session: &mut Session,
    requests: &[Submission; N],
) -> Result<(u32, usize), Failure> {
    let first = session.publish(requests)?;
    session.enter_and_wait(first);
    let rest: [_; N] = core::array::from_fn(|index| cancel(first.wrapping_add(index as u32)));
    session.publish(&rest)?;
    session.enter_and_wait(first);
    Ok((first, 2 * N))
}

// The next message's kind and bytes, kind 0 being an empty one. Nothing stays pending on the ring afterwards.
pub(super) fn receive<'mail>(
    session: &mut Session,
    data: &mut Data,
    from: u64,
    patience: Patience,
    mail: &'mail mut [u8; MAIL_BYTES],
) -> Result<Option<(u8, &'mail [u8])>, Failure> {
    let mut header = [0; message::ENTRIES_AT];
    header[message::VERSION_AT..][..4].copy_from_slice(&message::VERSION.to_le_bytes());
    header[message::BYTE_CAPACITY..][..4].copy_from_slice(&(MAIL_BYTES as u32).to_le_bytes());
    data.write(0, &header);
    let read = Submission {
        handle: from,
        ..Submission::simple(Opcode::ChannelRead, 0, 0)
    };
    let mut answers = [Completion {
        token: 0,
        status: 0,
        value: 0,
        extra: 0,
    }; 6];
    let (first, count) = match patience {
        Patience::Poll => {
            // Entered together, so the kernel cancels what it could not serve at once.
            let first = session.publish(&[read])?;
            session.publish(&[cancel(first)])?;
            session.enter_and_wait(first);
            (first, 2)
        }
        Patience::Endless => {
            let first = session.publish(&[read])?;
            session.enter_and_wait(first);
            (first, 1)
        }
        Patience::For(nanoseconds) => {
            let timer = Submission::simple(Opcode::Timer, 0, nanoseconds);
            wait_for_any(session, &[read, timer])?
        }
        Patience::Device(generation, limit) => {
            let message = Submission::simple(Opcode::DeviceMessage, 0, generation);
            match limit {
                Some(nanoseconds) => {
                    let timer = Submission::simple(Opcode::Timer, 0, nanoseconds);
                    wait_for_any(session, &[read, message, timer])?
                }
                None => wait_for_any(session, &[read, message])?,
            }
        }
    };
    session.collect(first, &mut answers[..count])?;
    let answer = answers[..count]
        .iter()
        .find(|answer| answer.token == first)
        .ok_or(Failure::Ring)?;
    match answer.status {
        status::OK => {}
        status::CANCELLED => return Ok(None),
        code => return Err(Failure::Refused(Opcode::ChannelRead, code)),
    }
    let mut reply = [0; 8];
    data.read(message::REPLY, &mut reply);
    let reply = u64::from_le_bytes(reply);
    // No peer here calls, and each call received leaves a reply right in this program's table.
    if reply != 0 {
        session.simple(Opcode::Close, reply)?;
        return Err(Failure::Refused(Opcode::ChannelRead, status::DENIED));
    }
    let mail = mail
        .get_mut(..answer.value as usize)
        .ok_or(Failure::Child)?;
    data.read(message::BYTES_AT, mail);
    Ok(Some(
        mail.split_first()
            .map_or((0, &[]), |(&kind, bytes)| (kind, bytes)),
    ))
}
