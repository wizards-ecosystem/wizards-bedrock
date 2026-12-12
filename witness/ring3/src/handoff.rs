use native_abi::ring::{Opcode, Submission, status};
use native_abi::witness::behaviour::{HANDOFF_SOURCE, HANDOFF_SUCCESSOR};
use native_abi::{Rights, message, wait, witness};
use witness_rt::{Data, Entry};

use crate::ENDPOINT;
use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};

const HANDOFF: u64 = 0;

pub(super) fn take(program: &mut BootProgram, world: u64) -> Result<[u64; 2], Failure> {
    let (source, transport) = program.spawn_connected(child(world, HANDOFF_SOURCE))?;
    let result = check_exit(program, source)
        .and_then(|()| receive(&mut program.session, &mut program.data, transport, HANDOFF));
    let closed = program.handle(Opcode::Close, transport);
    let received = result?;
    closed?;
    Ok(received)
}

pub(super) fn give(
    program: &mut BootProgram,
    world: u64,
    endpoints: [u64; 2],
) -> Result<(), Failure> {
    let (successor, transport) = program.spawn_connected(child(world, HANDOFF_SUCCESSOR))?;
    let sent = send(
        &mut program.session,
        &mut program.data,
        transport,
        HANDOFF,
        &endpoints.map(|endpoint| (endpoint, ENDPOINT)),
    );
    let closed = program.handle(Opcode::Close, transport);
    sent?;
    closed?;
    check_exit(program, successor)
}

fn child(world: u64, argument: u64) -> Child {
    Child {
        world,
        argument,
        stack_pages: STACK_PAGES,
        grants: None,
    }
}

fn check_exit(program: &mut BootProgram, child: u64) -> Result<(), Failure> {
    if program.wait(child)? != (wait::EXITED, witness::AGREED) {
        return Err(Failure::Child);
    }
    Ok(())
}

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let transport = entry.bootstrap_handle();
    if entry.argument() == HANDOFF_SOURCE {
        let pair = session.simple(Opcode::ChannelCreate, 0)?;
        for (to, messages) in [(pair.value, [1, 2]), (pair.extra, [3, 4])] {
            for message in messages {
                send(&mut session, &mut data, to, message, &[])?;
            }
        }
        return send(
            &mut session,
            &mut data,
            transport,
            HANDOFF,
            &[(pair.value, ENDPOINT), (pair.extra, ENDPOINT)],
        );
    }

    let [first, second] = receive(&mut session, &mut data, transport, HANDOFF)?;
    session.simple(Opcode::Close, transport)?;
    send(&mut session, &mut data, second, 5, &[])?;
    for message in [3, 4, 5] {
        receive::<0>(&mut session, &mut data, first, message)?;
    }
    session.simple(Opcode::Close, first)?;
    for message in [1, 2] {
        receive::<0>(&mut session, &mut data, second, message)?;
    }
    match receive::<0>(&mut session, &mut data, second, HANDOFF) {
        Err(Failure::Refused(Opcode::ChannelRead, status::PEER_CLOSED)) => {}
        _ => return Err(Failure::Child),
    }
    session.simple(Opcode::Close, second)?;
    Ok(())
}

pub(super) fn send(
    session: &mut Session,
    data: &mut Data,
    to: u64,
    number: u64,
    handles: &[(u64, Rights)],
) -> Result<(), Failure> {
    send_packet(session, data, to, &number.to_le_bytes(), handles)
}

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

pub(super) fn receive<const N: usize>(
    session: &mut Session,
    data: &mut Data,
    from: u64,
    expected: u64,
) -> Result<[u64; N], Failure> {
    let (value, handles) = read(session, data, from)?;
    if value != expected {
        return Err(Failure::Child);
    }
    Ok(handles)
}

pub(super) fn read<const N: usize>(
    session: &mut Session,
    data: &mut Data,
    from: u64,
) -> Result<(u64, [u64; N]), Failure> {
    let (payload, handles) = read_packet(session, data, from)?;
    Ok((u64::from_le_bytes(payload), handles))
}

pub(super) fn read_packet<const B: usize, const N: usize>(
    session: &mut Session,
    data: &mut Data,
    from: u64,
) -> Result<([u8; B], [u64; N]), Failure> {
    let mut header = [0; message::ENTRIES_AT];
    put_word(&mut header, message::VERSION_AT, message::VERSION);
    put_word(&mut header, message::BYTE_CAPACITY, B as u32);
    put_word(&mut header, message::HANDLE_CAPACITY, N as u32);
    data.write(0, &header);
    let answer = session.simple(Opcode::ChannelRead, from)?;
    let mut payload = [0; B];
    data.read(message::BYTES_AT, &mut payload);
    if answer.value != B as u64 || answer.extra != N as u64 {
        return Err(Failure::Child);
    }
    let mut handles = [0; N];
    for (index, handle) in handles.iter_mut().enumerate() {
        let mut entry = [0; 8];
        let at = message::ENTRIES_AT + index * message::ENTRY_BYTES;
        data.read(at, &mut entry);
        *handle = u64::from_le_bytes(entry);
    }
    Ok((payload, handles))
}

fn put_word(bytes: &mut [u8], at: usize, value: u32) {
    bytes[at..][..4].copy_from_slice(&value.to_le_bytes());
}

pub(super) fn offer<const N: usize>(
    program: &mut BootProgram,
    channel: u64,
    generation: u64,
    resources: [(u64, Rights); N],
) -> Result<(), Failure> {
    offer_packet(program, channel, &generation.to_le_bytes(), resources)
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
