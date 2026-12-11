use core::sync::atomic::{Ordering, fence};

use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::{BLOCK_PENDING, BLOCK_REPLAY};
use native_abi::{PAGE_BYTES, Rights, wait, witness};
use virtio::block::queue::{AVAILABLE, COMPLETION_BYTES, DATA, PAGES, REQUEST, STATUS};
use virtio::{block, split};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::supervisor::{CHILD_FRAMES_PER_COLOUR, with_world};

const QUEUE: u64 = 0x4000_0000;
const SHARDS: usize = 4;
const QUEUE_PAGES: u32 = (SHARDS * PAGES) as u32;
const SUBMITTED: u64 = 1;
const COMPLETED: u64 = 2;
const INTERRUPT_TIMEOUT_NS: u64 = 1_000_000_000;

struct Connection {
    process: u64,
    channel: u64,
    generation: u64,
    queues: usize,
}

pub(super) fn exercise(program: &mut BootProgram) -> Result<bool, Failure> {
    let memory = match program.session.submit(Submission {
        second: 1,
        flags: flags::BLOCK_QUEUE,
        ..Submission::simple(Opcode::MemoryCreate, 0, u64::from(QUEUE_PAGES))
    }) {
        Ok(answer) => answer.value,
        Err(Failure::Refused(Opcode::MemoryCreate, status::UNAVAILABLE)) => return Ok(false),
        Err(failure) => return Err(failure),
    };
    map(&mut program.session, memory, 0)?;
    let first = with_world(program, CHILD_FRAMES_PER_COLOUR, |program, world| {
        let first = spawn(program, world, memory, BLOCK_PENDING)?;
        handoff::receive::<0>(
            &mut program.session,
            &mut program.data,
            first.channel,
            SUBMITTED,
        )?;
        Ok(first)
    })?;
    if program.wait(first.process)?.0 != wait::KILLED {
        return Err(Failure::Child);
    }
    program.handle(Opcode::Close, first.channel)?;
    with_world(program, CHILD_FRAMES_PER_COLOUR, |program, world| {
        let replacement = spawn(program, world, memory, BLOCK_REPLAY)?;
        if replacement.generation <= first.generation || replacement.queues != first.queues {
            return Err(Failure::Child);
        }
        handoff::receive::<0>(
            &mut program.session,
            &mut program.data,
            replacement.channel,
            COMPLETED,
        )?;
        program.handle(Opcode::Close, replacement.channel)?;
        if program.wait(replacement.process)? != (wait::EXITED, witness::AGREED) {
            return Err(Failure::Child);
        }
        for shard in 0..replacement.queues {
            verify(&Data::mapped(queue_base(shard) + PAGE_BYTES as u64))?;
        }
        Ok(())
    })?;
    program.session.submit(Submission {
        length: QUEUE_PAGES,
        ..Submission::simple(Opcode::Unmap, 0, QUEUE)
    })?;
    program.handle(Opcode::Close, memory)?;
    Ok(true)
}

fn spawn(
    program: &mut BootProgram,
    world: u64,
    memory: u64,
    argument: u64,
) -> Result<Connection, Failure> {
    let attached = program.session.submit(Submission {
        handle: world,
        second: memory,
        ..Submission::simple(Opcode::VirtioBlockAttach, 0, 0)
    })?;
    let generation = attached.value;
    let queues = queue_count(attached.extra)?;
    let (process, channel) = program.spawn_connected(Child {
        world,
        argument,
        stack_pages: STACK_PAGES,
        grants: None,
    })?;
    let rights = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
    let sent = program
        .session
        .submit(Submission::about(
            Opcode::Duplicate,
            0,
            memory,
            u64::from(rights.union(Rights::TRANSFER).bits()),
        ))?
        .value;
    let offered = handoff::send(
        &mut program.session,
        &mut program.data,
        channel,
        generation,
        &[(sent, rights)],
    );
    if offered.is_err() {
        let _ = program.handle(Opcode::Close, sent);
    }
    offered?;
    handoff::send(
        &mut program.session,
        &mut program.data,
        channel,
        queues as u64,
        &[],
    )?;
    Ok(Connection {
        process,
        channel,
        generation,
        queues,
    })
}

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (generation, [memory]) = handoff::read(&mut session, &mut data, channel)?;
    let (queues, []) = handoff::read(&mut session, &mut data, channel)?;
    let queues = queue_count(queues)?;
    let replay = entry.argument() == BLOCK_REPLAY;
    if generation == 0 {
        return Err(Failure::Child);
    }
    map(&mut session, memory, flags::MAP_WRITE)?;
    if !replay {
        submit_read(&mut session, generation, queues - 1, false)?;
        handoff::send(&mut session, &mut data, channel, SUBMITTED, &[])?;
        handoff::read::<0>(&mut session, &mut data, channel)?;
        return Err(Failure::Child);
    }
    for shard in 0..queues {
        let sequence = submit_read(&mut session, generation, shard, true)?;
        wait_read(&mut session, generation, shard, sequence)?;
    }
    handoff::send(&mut session, &mut data, channel, COMPLETED, &[])?;
    Ok(())
}

fn submit_read(
    session: &mut Session,
    generation: u64,
    shard: usize,
    interrupt: bool,
) -> Result<u64, Failure> {
    let address = session.submit(Submission {
        length: shard as u32,
        ..Submission::simple(Opcode::VirtioBlockQueue, 0, generation)
    })?;
    if interrupt
        && shard == 0
        && !matches!(
            session.submit(Submission::simple(
                Opcode::VirtioBlockNotify,
                0,
                generation - 1
            )),
            Err(Failure::Refused(Opcode::VirtioBlockNotify, status::DENIED))
        )
    {
        return Err(Failure::Child);
    }
    let base = queue_base(shard);
    let mut outbound = Data::mapped(base);
    let mut inbound = Data::mapped(base + PAGE_BYTES as u64);
    outbound.write(
        0,
        &split::descriptor(
            address.value + REQUEST as u64,
            block::REQUEST_BYTES,
            false,
            Some(1),
        ),
    );
    outbound.write(
        split::DESCRIPTOR_BYTES,
        &split::descriptor(
            address.extra + DATA as u64,
            block::SECTOR_BYTES,
            true,
            Some(2),
        ),
    );
    outbound.write(
        2 * split::DESCRIPTOR_BYTES,
        &split::descriptor(address.extra + STATUS as u64, 1, true, None),
    );
    outbound.write(REQUEST, &block::read_request(shard as u64));
    outbound.write_u16(AVAILABLE, if interrupt { 0 } else { split::NO_INTERRUPT });
    outbound.write_u16(AVAILABLE + split::RING_ELEMENTS, 0);
    inbound.write(DATA, &[0xa5; block::SECTOR_BYTES as usize]);
    inbound.write(STATUS, &[u8::MAX]);
    fence(Ordering::Release);
    outbound.write_u16(AVAILABLE + split::RING_INDEX, 1);
    Ok(session
        .submit(Submission {
            length: shard as u32,
            ..Submission::simple(Opcode::VirtioBlockNotify, 0, generation)
        })?
        .value)
}

fn wait_read(
    session: &mut Session,
    generation: u64,
    shard: usize,
    mut sequence: u64,
) -> Result<(), Failure> {
    let inbound = Data::mapped(queue_base(shard) + PAGE_BYTES as u64);
    let uptime = Submission::simple(Opcode::Uptime, 0, 0);
    let deadline = session
        .submit(uptime)?
        .value
        .saturating_add(INTERRUPT_TIMEOUT_NS);
    loop {
        let remaining = deadline.saturating_sub(session.submit(uptime)?.value);
        if remaining == 0 {
            return Err(Failure::Child);
        }
        sequence = session
            .submit(Submission {
                second: sequence,
                offset: remaining,
                length: shard as u32,
                ..Submission::simple(Opcode::VirtioBlockInterrupt, 0, generation)
            })?
            .value;
        if inbound.read_u16(split::RING_INDEX) == 1 {
            return verify(&inbound);
        }
    }
}

fn map(session: &mut Session, memory: u64, access: u64) -> Result<(), Failure> {
    session.map(0, memory, QUEUE, QUEUE_PAGES, access)
}

fn queue_count(count: u64) -> Result<usize, Failure> {
    usize::try_from(count)
        .ok()
        .filter(|count| (1..=SHARDS).contains(count))
        .ok_or(Failure::Child)
}

fn queue_base(shard: usize) -> u64 {
    QUEUE + (shard * PAGES * PAGE_BYTES) as u64
}

fn verify(inbound: &Data) -> Result<(), Failure> {
    if inbound.read_u16(split::RING_INDEX) != 1 {
        return Err(Failure::Child);
    }
    fence(Ordering::Acquire);
    let mut element = [0; split::USED_ELEMENT_BYTES];
    let mut status = [u8::MAX];
    let mut data = [0; block::SECTOR_BYTES as usize];
    inbound.read(split::RING_ELEMENTS, &mut element);
    inbound.read(STATUS, &mut status);
    inbound.read(DATA, &mut data);
    let [a, b, c, d, e, f, g, h] = element;
    if u32::from_le_bytes([a, b, c, d]) != 0
        || u32::from_le_bytes([e, f, g, h]) != COMPLETION_BYTES
        || status != [block::STATUS_OK]
        || data.iter().any(|&byte| byte != 0)
    {
        return Err(Failure::Child);
    }
    Ok(())
}
