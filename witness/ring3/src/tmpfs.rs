use native_abi::ring::{Opcode, Submission, status};
use native_abi::{
    tmpfs::{
        CAPACITY, CLOSE, COMMAND_AT, CREATE, DATA_AT, FILES, HANDLES, LENGTH_AT, LOOKUP, OK,
        PACKET, PAYLOAD, READ, REFUSED, RESPONSE_LENGTH_AT, Request, Response, SHUTDOWN, TOKEN_AT,
        TRUNCATE, UNLINK, VERSION, VERSION_SHIFT, WRITE,
    },
    wait, witness,
};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, Session};
use crate::handoff;
use crate::supervisor::{CHILD_FRAMES_PER_COLOUR, with_world};

const LIMIT: usize = CAPACITY;
type Store = ::tmpfs::Tmpfs<1, FILES, PAYLOAD, CAPACITY>;

fn word(packet: &[u8; PACKET], at: usize) -> u64 {
    let mut bytes = [0; 8];
    bytes.copy_from_slice(&packet[at..at + 8]);
    u64::from_le_bytes(bytes)
}

fn put(packet: &mut [u8; PACKET], at: usize, value: u64) {
    packet[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

fn file(
    handles: &[Option<(u64, ::tmpfs::FileId)>; HANDLES],
    token: u64,
) -> Result<::tmpfs::FileId, ::tmpfs::Error> {
    handles
        .iter()
        .flatten()
        .find(|(handle, _)| *handle == token)
        .map(|(_, file)| *file)
        .ok_or(::tmpfs::Error::Stale)
}

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let mut store = Store::new();
    let world = store.create_world(LIMIT).map_err(|_| Failure::Child)?;
    let mut handles: [Option<(u64, ::tmpfs::FileId)>; HANDLES] = [None; HANDLES];
    let mut seed = [0; 8];
    let drawn = session.submit(Submission {
        length: seed.len() as u32,
        ..Submission::simple(Opcode::Random, 0, 0)
    })?;
    if drawn.value != seed.len() as u64 {
        return Err(Failure::Child);
    }
    data.read(0, &mut seed);
    let namespace = u64::from_le_bytes(seed);
    let mut next = 1u64;
    loop {
        let (request, []) =
            match handoff::read_packet::<PACKET, 0>(&mut session, &mut data, channel) {
                Ok(packet) => packet,
                Err(Failure::Refused(Opcode::ChannelRead, status::PEER_CLOSED)) => break,
                Err(error) => return Err(error),
            };
        let mut reply = [0; PACKET];
        let mut shutdown = false;
        let result: Result<(), ::tmpfs::Error> = (|| {
            let request = Request::decode(&request).map_err(|_| ::tmpfs::Error::NotFound)?;
            match request {
                Request::Create(name) | Request::Lookup(name) => {
                    let slot = handles
                        .iter()
                        .position(Option::is_none)
                        .ok_or(::tmpfs::Error::NoSpace)?;
                    let ordinal = next
                        .checked_add(u64::from(next == namespace))
                        .ok_or(::tmpfs::Error::NoSpace)?;
                    let successor = ordinal.checked_add(1).ok_or(::tmpfs::Error::NoSpace)?;
                    let token = ordinal ^ namespace;
                    let file = if matches!(request, Request::Create(_)) {
                        store.create(world, name)?
                    } else {
                        store.lookup(world, name)?
                    };
                    next = successor;
                    handles[slot] = Some((token, file));
                    put(&mut reply, TOKEN_AT, token);
                }
                Request::Read {
                    token,
                    offset,
                    length,
                } => {
                    let file = file(&handles, token)?;
                    let offset = usize::try_from(offset).map_err(|_| ::tmpfs::Error::NoSpace)?;
                    let count =
                        store.read(world, file, offset, &mut reply[DATA_AT..DATA_AT + length])?;
                    put(&mut reply, RESPONSE_LENGTH_AT, count as u64);
                }
                Request::Write {
                    token,
                    offset,
                    bytes,
                } => {
                    let file = file(&handles, token)?;
                    let offset = usize::try_from(offset).map_err(|_| ::tmpfs::Error::NoSpace)?;
                    let count = store.write(world, file, offset, bytes)?;
                    put(&mut reply, RESPONSE_LENGTH_AT, count as u64);
                }
                Request::Truncate { token, length } => {
                    let file = file(&handles, token)?;
                    store.truncate(
                        world,
                        file,
                        usize::try_from(length).map_err(|_| ::tmpfs::Error::NoSpace)?,
                    )?;
                }
                Request::Unlink { token } => {
                    let file = file(&handles, token)?;
                    store.unlink(world, file)?;
                    for entry in &mut handles {
                        if entry.is_some_and(|(_, candidate)| candidate == file) {
                            *entry = None;
                        }
                    }
                }
                Request::Close { token } => {
                    let slot = handles
                        .iter()
                        .position(|entry| entry.is_some_and(|(handle, _)| handle == token))
                        .ok_or(::tmpfs::Error::Stale)?;
                    handles[slot] = None;
                }
                Request::Shutdown => shutdown = true,
            }
            Ok(())
        })();
        put(
            &mut reply,
            COMMAND_AT,
            (VERSION << VERSION_SHIFT) | if result.is_ok() { OK } else { REFUSED },
        );
        match handoff::send_packet(&mut session, &mut data, channel, &reply, &[]) {
            Ok(()) => {}
            Err(Failure::Refused(Opcode::ChannelWrite, status::PEER_CLOSED)) => break,
            Err(error) => return Err(error),
        }
        if shutdown && result.is_ok() {
            break;
        }
    }
    store.destroy_world(world).map_err(|_| Failure::Child)?;
    session.simple(Opcode::Close, channel)?;
    Ok(())
}

fn request(
    program: &mut BootProgram,
    channel: u64,
    op: u64,
    handle: u64,
    offset: u64,
    bytes: &[u8],
    len: usize,
) -> Result<[u8; PACKET], Failure> {
    let request = match op {
        CREATE if bytes.len() == len => Request::Create(bytes),
        LOOKUP if bytes.len() == len => Request::Lookup(bytes),
        READ if bytes.is_empty() => Request::Read {
            token: handle,
            offset,
            length: len,
        },
        WRITE if bytes.len() == len => Request::Write {
            token: handle,
            offset,
            bytes,
        },
        TRUNCATE if bytes.is_empty() && len == 0 => Request::Truncate {
            token: handle,
            length: offset,
        },
        UNLINK if bytes.is_empty() && len == 0 => Request::Unlink { token: handle },
        CLOSE if bytes.is_empty() && len == 0 => Request::Close { token: handle },
        SHUTDOWN if bytes.is_empty() && len == 0 => Request::Shutdown,
        _ => return Err(Failure::Child),
    };
    let packet = request.encode().map_err(|_| Failure::Child)?;
    handoff::send_packet(
        &mut program.session,
        &mut program.data,
        channel,
        &packet,
        &[],
    )?;
    let (reply, []) =
        handoff::read_packet::<PACKET, 0>(&mut program.session, &mut program.data, channel)?;
    Response::decode(&reply, request).map_err(|_| Failure::Child)?;
    Ok(reply)
}

fn expect(
    program: &mut BootProgram,
    channel: u64,
    op: u64,
    handle: u64,
    offset: u64,
    bytes: &[u8],
    (len, expected): (usize, u64),
) -> Result<[u8; PACKET], Failure> {
    let reply = request(program, channel, op, handle, offset, bytes, len)?;
    if word(&reply, COMMAND_AT) != (VERSION << VERSION_SHIFT) | expected {
        return Err(Failure::Child);
    }
    Ok(reply)
}

pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    with_world(program, CHILD_FRAMES_PER_COLOUR, |program, world| {
        let server = Child {
            world,
            argument: witness::behaviour::TMPFS,
            stack_pages: 32,
            grants: None,
        };
        let (process, channel) = program.spawn_connected(server)?;
        match program.spawn_connected(server) {
            Err(Failure::Refused(Opcode::ProcessSpawn, status::LIMIT)) => {}
            Err(failure) => return Err(failure),
            Ok(_) => return Err(Failure::Child),
        }
        let reply = expect(program, channel, CREATE, 0, 0, b"file", (4, OK))?;
        let file = word(&reply, TOKEN_AT);
        let mut aliases = [0; HANDLES - 1];
        for alias in &mut aliases {
            *alias = word(
                &expect(program, channel, LOOKUP, 0, 0, b"file", (4, OK))?,
                TOKEN_AT,
            );
        }
        expect(program, channel, CREATE, 0, 0, b"unmade", (6, REFUSED))?;
        for alias in aliases {
            expect(program, channel, CLOSE, alias, 0, &[], (0, OK))?;
        }
        expect(program, channel, LOOKUP, 0, 0, b"unmade", (6, REFUSED))?;
        expect(program, channel, WRITE, file, 0, b"safe", (4, OK))?;
        for (command, length) in [
            ((VERSION << VERSION_SHIFT) | WRITE, (PAYLOAD + 1) as u64),
            (((VERSION + 1) << VERSION_SHIFT) | UNLINK, 0),
            ((VERSION << VERSION_SHIFT) | 99, 0),
            (((VERSION + 1) << VERSION_SHIFT) | SHUTDOWN, 0),
        ] {
            let mut malformed = [0; PACKET];
            put(&mut malformed, COMMAND_AT, command);
            put(&mut malformed, TOKEN_AT, file);
            put(&mut malformed, LENGTH_AT, length);
            handoff::send_packet(
                &mut program.session,
                &mut program.data,
                channel,
                &malformed,
                &[],
            )?;
            let (reply, []) = handoff::read_packet::<PACKET, 0>(
                &mut program.session,
                &mut program.data,
                channel,
            )?;
            if word(&reply, COMMAND_AT) != (VERSION << VERSION_SHIFT) | REFUSED {
                return Err(Failure::Child);
            }
        }
        let reply = expect(program, channel, READ, file, 0, &[], (4, OK))?;
        if word(&reply, RESPONSE_LENGTH_AT) != 4 || &reply[DATA_AT..DATA_AT + 4] != b"safe" {
            return Err(Failure::Child);
        }
        expect(program, channel, TRUNCATE, file, 0, &[], (0, OK))?;
        let alias = word(
            &expect(program, channel, LOOKUP, 0, 0, b"file", (4, OK))?,
            TOKEN_AT,
        );
        let second = word(
            &expect(program, channel, CREATE, 0, 0, b"second", (6, OK))?,
            TOKEN_AT,
        );
        let third = word(
            &expect(program, channel, CREATE, 0, 0, b"third", (5, OK))?,
            TOKEN_AT,
        );
        let fourth = word(
            &expect(program, channel, CREATE, 0, 0, b"fourth", (6, OK))?,
            TOKEN_AT,
        );
        expect(program, channel, CREATE, 0, 0, b"fifth", (5, REFUSED))?;
        expect(program, channel, WRITE, second, 0, b"second", (6, OK))?;
        expect(program, channel, WRITE, third, 0, b"third", (5, OK))?;
        expect(program, channel, WRITE, fourth, 0, b"fourth", (6, OK))?;
        with_world(program, CHILD_FRAMES_PER_COLOUR, |program, other_world| {
            let (other, other_channel) = program.spawn_connected(Child {
                world: other_world,
                argument: witness::behaviour::TMPFS,
                stack_pages: 32,
                grants: None,
            })?;
            expect(program, other_channel, LOOKUP, 0, 0, b"file", (4, REFUSED))?;
            expect(program, other_channel, READ, alias, 0, &[], (1, REFUSED))?;
            let other_file = word(
                &expect(program, other_channel, CREATE, 0, 0, b"file", (4, OK))?,
                8,
            );
            expect(program, other_channel, READ, alias, 0, &[], (1, REFUSED))?;
            expect(program, other_channel, READ, file, 0, &[], (1, REFUSED))?;
            expect(program, channel, READ, other_file, 0, &[], (1, REFUSED))?;
            expect(
                program,
                other_channel,
                WRITE,
                other_file,
                0,
                b"private",
                (7, OK),
            )?;
            expect(program, other_channel, CLOSE, other_file, 0, &[], (0, OK))?;
            expect(
                program,
                other_channel,
                READ,
                other_file,
                0,
                &[],
                (1, REFUSED),
            )?;
            expect(program, other_channel, SHUTDOWN, 0, 0, &[], (0, OK))?;
            program.handle(Opcode::Close, other_channel)?;
            if program.wait(other)? != (wait::EXITED, witness::AGREED) {
                return Err(Failure::Child);
            }
            Ok(())
        })?;
        let reply = expect(program, channel, READ, file, 0, &[], (7, OK))?;
        if word(&reply, RESPONSE_LENGTH_AT) != 0 {
            return Err(Failure::Child);
        }
        expect(
            program,
            channel,
            WRITE,
            file,
            4090,
            b"crosses-page",
            (12, OK),
        )?;
        let reply = expect(program, channel, READ, file, 4088, &[], (14, OK))?;
        if word(&reply, RESPONSE_LENGTH_AT) != 14 || &reply[32..46] != b"\0\0crosses-page" {
            return Err(Failure::Child);
        }
        expect(program, channel, TRUNCATE, file, 4091, &[], (0, OK))?;
        expect(program, channel, TRUNCATE, file, 4102, &[], (0, OK))?;
        let reply = expect(program, channel, READ, file, 4091, &[], (11, OK))?;
        if reply[32..43] != [0; 11] {
            return Err(Failure::Child);
        }
        expect(
            program,
            channel,
            TRUNCATE,
            file,
            (LIMIT + 1) as u64,
            &[],
            (0, REFUSED),
        )?;
        let reply = expect(program, channel, READ, file, 4101, &[], (2, OK))?;
        if word(&reply, RESPONSE_LENGTH_AT) != 1 || reply[32] != 0 {
            return Err(Failure::Child);
        }
        expect(
            program,
            channel,
            TRUNCATE,
            file,
            (LIMIT - 17) as u64,
            &[],
            (0, OK),
        )?;
        expect(program, channel, WRITE, third, 5, b"!", (1, REFUSED))?;
        let reply = expect(program, channel, READ, third, 0, &[], (6, OK))?;
        if word(&reply, RESPONSE_LENGTH_AT) != 5 || &reply[DATA_AT..DATA_AT + 5] != b"third" {
            return Err(Failure::Child);
        }
        expect(program, channel, TRUNCATE, file, 4102, &[], (0, OK))?;
        expect(program, channel, WRITE, third, 5, b"!", (1, OK))?;
        let reply = expect(program, channel, READ, second, 0, &[], (6, OK))?;
        if word(&reply, RESPONSE_LENGTH_AT) != 6 || &reply[DATA_AT..DATA_AT + 6] != b"second" {
            return Err(Failure::Child);
        }
        expect(program, channel, UNLINK, file, 0, &[], (0, OK))?;
        expect(program, channel, READ, file, 0, &[], (1, REFUSED))?;
        expect(program, channel, READ, alias, 0, &[], (1, REFUSED))?;
        let reply = expect(program, channel, READ, third, 0, &[], (6, OK))?;
        if word(&reply, RESPONSE_LENGTH_AT) != 6 || &reply[DATA_AT..DATA_AT + 6] != b"third!" {
            return Err(Failure::Child);
        }
        let reply = expect(program, channel, READ, fourth, 0, &[], (6, OK))?;
        if word(&reply, RESPONSE_LENGTH_AT) != 6 || &reply[DATA_AT..DATA_AT + 6] != b"fourth" {
            return Err(Failure::Child);
        }
        let replacement = expect(program, channel, CREATE, 0, 0, b"file", (4, OK))?;
        let replacement = word(&replacement, TOKEN_AT);
        if replacement == file || replacement == alias {
            return Err(Failure::Child);
        }
        expect(program, channel, READ, file, 0, &[], (1, REFUSED))?;
        expect(program, channel, READ, alias, 0, &[], (1, REFUSED))?;
        expect(program, channel, TRUNCATE, replacement, 4102, &[], (0, OK))?;
        let reply = expect(program, channel, READ, second, 0, &[], (6, OK))?;
        if word(&reply, RESPONSE_LENGTH_AT) != 6 || &reply[DATA_AT..DATA_AT + 6] != b"second" {
            return Err(Failure::Child);
        }
        let reply = expect(program, channel, READ, replacement, 4088, &[], (14, OK))?;
        if reply[32..46] != [0; 14] {
            return Err(Failure::Child);
        }
        expect(program, channel, SHUTDOWN, 0, 0, &[], (0, OK))?;
        program.handle(Opcode::Close, channel)?;
        if program.wait(process)? != (wait::EXITED, witness::AGREED) {
            return Err(Failure::Child);
        }
        // Each Wait must make the world's one thread slot available without a retry.
        for _ in 0..3 {
            let (disconnected, channel) = program.spawn_connected(server)?;
            expect(program, channel, CREATE, 0, 0, b"abandoned", (9, OK))?;
            program.handle(Opcode::Close, channel)?;
            if program.wait(disconnected)? != (wait::EXITED, witness::AGREED) {
                return Err(Failure::Child);
            }
        }
        Ok(())
    })
}
