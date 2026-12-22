use native_abi::ring::{Opcode, status};
use native_abi::{Call, message};
use witness_rt::Data;

use crate::boot_program::{Failure, Session};
use crate::packet::{Packet, offer_room, take_packet};

// Takes the head message if there is one, and never waits. A handle the message did not bring is
// zero. A call, or a message of another length, is an error that leaves none of its handles behind.
pub(super) fn poll_packet<const B: usize, const N: usize>(
    session: &mut Session,
    data: &mut Data,
    from: u64,
) -> Result<Option<Packet<B, N>>, Failure> {
    offer_room::<B, N>(data);
    match witness_rt::call(Call::Receive, from) as u32 {
        status::OK => {}
        status::TIMED_OUT => return Ok(None),
        code => return Err(Failure::Refused(Opcode::ChannelRead, code)),
    }
    let mut header = [0; message::ENTRIES_AT];
    data.read(0, &mut header);
    let word = |at: usize| {
        u32::from_le_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    let reply = u64::from(word(message::REPLY)) | u64::from(word(message::REPLY + 4)) << u32::BITS;
    let (bytes, mut handles) = take_packet(data);
    let brought = (word(message::HANDLES) as usize).min(N);
    handles[brought..].fill(0);
    if word(message::BYTES) as usize == B && reply == 0 {
        return Ok(Some((bytes, handles)));
    }
    for handle in handles.into_iter().chain([reply]) {
        if handle != 0 {
            session.simple(Opcode::Close, handle)?;
        }
    }
    Err(Failure::Child)
}
