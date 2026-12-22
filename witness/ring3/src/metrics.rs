use native_abi::metrics::{BYTES, Metrics};
use native_abi::ring::{Opcode, Submission, status};
use native_abi::witness::behaviour::METERED;
use native_abi::{Call, message, wait, witness};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::packet::read_packet;
use crate::supervisor::with_world;
use crate::worlds::CHILD_FRAMES;

const REQUEST_BYTES: usize = 40;
const REPLY_BYTES: usize = 24;
const ECHOES: u64 = 5;
const READS: u64 = 2;

// Handle 0 names the caller's own world.
pub(super) fn read(session: &mut Session, data: &Data, world: u64) -> Result<Metrics, Failure> {
    let written = session
        .submit(Submission::about(Opcode::WorldMetrics, 0, world, 0).bytes(0, 0, BYTES as u32))?
        .value;
    let mut bytes = [0; BYTES];
    data.read(0, &mut bytes);
    Metrics::decode(&bytes)
        .filter(|_| written == BYTES as u64)
        .ok_or(Failure::Child)
}

// Each sample is taken while the child's one thread waits for the reply, so it is exact.
pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    with_world(program, CHILD_FRAMES, |program, world| {
        let (child, channel) = program.spawn_connected(Child {
            world,
            argument: METERED,
            stack_pages: STACK_PAGES,
            grants: None,
        })?;
        let before = sample(program, world, channel)?;
        let after = sample(program, world, channel)?;
        let ended = program.wait(child)?;
        program.handle(Opcode::Close, channel)?;
        let expected = Metrics {
            calls: before.calls + ECHOES + READS + 1,
            interrupts: after.interrupts,
            operations: before.operations + ECHOES + READS,
            messages_sent: before.messages_sent + 1,
            messages_received: before.messages_received + 1,
            bytes_sent: before.bytes_sent + REQUEST_BYTES as u64,
            bytes_received: before.bytes_received + REPLY_BYTES as u64,
            threads: 1,
            processes: 1,
            ..before
        };
        if ended != (wait::EXITED, witness::AGREED)
            || after != expected
            || before.interrupts.is_none()
            || after.interrupts < before.interrupts
        {
            return Err(Failure::Child);
        }
        Ok(())
    })
}

fn sample(program: &mut BootProgram, world: u64, channel: u64) -> Result<Metrics, Failure> {
    read_packet::<REQUEST_BYTES, 0>(&mut program.session, &mut program.data, channel)?;
    let mut right = [0; 8];
    program.data.read(message::REPLY, &mut right);
    let metrics = read(&mut program.session, &program.data, world)?;
    describe(&mut program.data, REPLY_BYTES, 0);
    program.handle(Opcode::Reply, u64::from_le_bytes(right))?;
    Ok(metrics)
}

fn describe(data: &mut Data, bytes: usize, room: usize) {
    let mut header = [0; message::ENTRIES_AT];
    for (at, value) in [
        (message::VERSION_AT, message::VERSION),
        (message::BYTES, bytes as u32),
        (message::BYTE_CAPACITY, room as u32),
    ] {
        header[at..][..4].copy_from_slice(&value.to_le_bytes());
    }
    data.write(0, &header);
}

// Two equal rounds, so whatever a first use costs falls in the first.
pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    for _ in 0..2 {
        for value in 0..ECHOES {
            session.submit(Submission::simple(Opcode::Echo, 0, value))?;
        }
        let first = read(&mut session, &data, 0)?;
        let second = read(&mut session, &data, 0)?;
        let expected = Metrics {
            calls: first.calls + 1,
            operations: first.operations + 1,
            interrupts: None,
            ..first
        };
        if second != expected {
            return Err(Failure::Child);
        }
        describe(&mut data, REQUEST_BYTES, REPLY_BYTES);
        let answered =
            witness_rt::call_with(Call::Call, [entry.bootstrap_handle(), 0, 0, u64::MAX, 0]);
        if answered != u64::from(status::OK) {
            return Err(Failure::Child);
        }
    }
    Ok(())
}
