use native_abi::ring::{Opcode, Submission};
use native_abi::{Rights, message};
use witness_rt::Data;

use crate::boot_program::{BootProgram, Failure, Session};

// The bytes of a message and the handles it brought.
pub(super) type Packet<const B: usize, const N: usize> = ([u8; B], [u64; N]);

pub(super) fn send_packet(
    session: &mut Session,
    data: &mut Data,
    to: u64,
    bytes: &[u8],
    handles: &[(u64, Rights)],
) -> Result<(), Failure> {
    let mut packet = [0; message::BYTES_AT];
    put_word(&mut packet, message::VERSION_AT, message::VERSION);
    put_word(&mut packet, message::BYTES, bytes.len() as u32);
    put_word(&mut packet, message::HANDLES, handles.len() as u32);
    for (index, (handle, rights)) in handles.iter().enumerate() {
        let at = message::ENTRIES_AT + index * message::ENTRY_BYTES;
        packet[at..][..8].copy_from_slice(&handle.to_le_bytes());
        put_word(&mut packet, at + 8, rights.bits());
    }
    data.write(0, &packet);
    data.write(message::BYTES_AT, bytes);
    session.simple(Opcode::ChannelWrite, to)?;
    Ok(())
}

pub(super) fn read_packet<const B: usize, const N: usize>(
    session: &mut Session,
    data: &mut Data,
    from: u64,
) -> Result<Packet<B, N>, Failure> {
    offer_room::<B, N>(data);
    let answer = session.simple(Opcode::ChannelRead, from)?;
    if answer.value != B as u64 || answer.extra != N as u64 {
        return Err(Failure::Child);
    }
    Ok(take_packet(data))
}

pub(super) fn offer_room<const B: usize, const N: usize>(data: &mut Data) {
    let mut header = [0; message::ENTRIES_AT];
    put_word(&mut header, message::VERSION_AT, message::VERSION);
    put_word(&mut header, message::BYTE_CAPACITY, B as u32);
    put_word(&mut header, message::HANDLE_CAPACITY, N as u32);
    data.write(0, &header);
}

pub(super) fn take_packet<const B: usize, const N: usize>(data: &Data) -> Packet<B, N> {
    let mut payload = [0; B];
    data.read(message::BYTES_AT, &mut payload);
    let mut handles = [0; N];
    for (index, handle) in handles.iter_mut().enumerate() {
        let mut entry = [0; 8];
        let at = message::ENTRIES_AT + index * message::ENTRY_BYTES;
        data.read(at, &mut entry);
        *handle = u64::from_le_bytes(entry);
    }
    (payload, handles)
}

pub(super) fn offer_packet<const N: usize>(
    program: &mut BootProgram,
    channel: u64,
    bytes: &[u8],
    resources: [(u64, Rights); N],
) -> Result<(), Failure> {
    let mut sent = [(0, Rights::READ); N];
    let mut count = 0;
    let result = (|| {
        for (handle, rights) in resources {
            let copy = program
                .session
                .submit(Submission::about(
                    Opcode::Duplicate,
                    0,
                    handle,
                    u64::from(rights.union(Rights::TRANSFER).bits()),
                ))?
                .value;
            sent[count] = (copy, rights);
            count += 1;
        }
        send_packet(
            &mut program.session,
            &mut program.data,
            channel,
            bytes,
            &sent,
        )
    })();
    if result.is_err() {
        for (handle, _) in sent[..count].iter().copied() {
            let _ = program.handle(Opcode::Close, handle);
        }
    }
    result
}

fn put_word(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..][..4].copy_from_slice(&value.to_le_bytes());
}
