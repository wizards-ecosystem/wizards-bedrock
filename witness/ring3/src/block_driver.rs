use core::ops::Range;

use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::{BLOCK_PENDING, BLOCK_REPLAY};
use native_abi::witness::block_write::{BATCH, FIRST_SECTOR, INTENTS, pattern};
use native_abi::{PAGE_BYTES, Rights, wait, witness};
use virtio::block::queue::{COMPLETION_BYTES, PAGES};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::supervisor::{CHILD_FRAMES_PER_COLOUR, with_world};

mod queue;

use queue::{Operation, Queue, SECTOR_BYTES, verify_completion, verify_data};

const QUEUE: u64 = 0x4000_0000;
const JOURNAL: u64 = 0x4001_0000;
const SHARDS: usize = 4;
const QUEUE_PAGES: u32 = (SHARDS * PAGES) as u32;
const JOURNAL_PAGES: u32 = 2;
const WRITE_MODE: u64 = 1 << 32;
const SUBMITTED: u64 = 1;
const COMPLETED: u64 = 2;

struct Connection {
    process: u64,
    channel: u64,
    generation: u64,
    queues: usize,
}

struct Journal {
    handle: u64,
    acknowledged: usize,
}

impl Journal {
    fn create(session: &mut Session) -> Result<Self, Failure> {
        let handle = session
            .submit(Submission {
                second: 1,
                flags: flags::SHAREABLE,
                ..Submission::simple(Opcode::MemoryCreate, 0, u64::from(JOURNAL_PAGES))
            })?
            .value;
        session.map(0, handle, JOURNAL, JOURNAL_PAGES, flags::MAP_WRITE)?;
        for index in 0..INTENTS {
            let (mut page, offset) = journal_slot(index);
            page.write(offset, &(FIRST_SECTOR + index as u64).to_le_bytes());
            page.write(offset + size_of::<u64>(), &[pattern(index); SECTOR_BYTES]);
        }
        Ok(Self {
            handle,
            acknowledged: 0,
        })
    }

    fn acknowledge(
        &mut self,
        program: &mut BootProgram,
        channel: u64,
        through: usize,
    ) -> Result<(), Failure> {
        handoff::receive::<0>(
            &mut program.session,
            &mut program.data,
            channel,
            through as u64,
        )?;
        self.acknowledged = through;
        Ok(())
    }
}

pub(super) fn exercise(program: &mut BootProgram) -> Result<bool, Failure> {
    let queue = match program.session.submit(Submission {
        second: 1,
        flags: flags::BLOCK_QUEUE,
        ..Submission::simple(Opcode::MemoryCreate, 0, u64::from(QUEUE_PAGES))
    }) {
        Ok(answer) => answer,
        Err(Failure::Refused(Opcode::MemoryCreate, status::UNAVAILABLE)) => return Ok(false),
        Err(failure) => return Err(failure),
    };
    let memory = queue.value;
    program.session.map(0, memory, QUEUE, QUEUE_PAGES, 0)?;
    let mut journal = (queue.extra == 1)
        .then(|| Journal::create(&mut program.session))
        .transpose()?;
    let first = with_world(program, CHILD_FRAMES_PER_COLOUR, |program, world| {
        let first = spawn(program, world, memory, BLOCK_PENDING, journal.as_ref())?;
        if let Some(journal) = journal.as_mut() {
            journal.acknowledge(program, first.channel, BATCH)?;
        }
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
        let replacement = spawn(program, world, memory, BLOCK_REPLAY, journal.as_ref())?;
        if replacement.generation <= first.generation || replacement.queues != first.queues {
            return Err(Failure::Child);
        }
        if let Some(journal) = journal.as_mut() {
            journal.acknowledge(program, replacement.channel, INTENTS)?;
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
        if journal.is_none() {
            for shard in 0..replacement.queues {
                let inbound = inbound(shard);
                verify_completion(&inbound, 1, COMPLETION_BYTES)?;
                verify_data(&inbound, &[0; SECTOR_BYTES])?;
            }
        }
        Ok(())
    })?;
    if let Some(journal) = journal {
        close(program, journal.handle, JOURNAL, JOURNAL_PAGES)?;
    }
    close(program, memory, QUEUE, QUEUE_PAGES)?;
    Ok(true)
}

fn close(program: &mut BootProgram, memory: u64, address: u64, length: u32) -> Result<(), Failure> {
    program.session.submit(Submission {
        length,
        ..Submission::simple(Opcode::Unmap, 0, address)
    })?;
    program.handle(Opcode::Close, memory).map(|_| ())
}

fn spawn(
    program: &mut BootProgram,
    world: u64,
    memory: u64,
    argument: u64,
    journal: Option<&Journal>,
) -> Result<Connection, Failure> {
    let attached = program.session.submit(Submission {
        handle: world,
        second: memory,
        flags: if journal.is_some() {
            flags::BLOCK_WRITE
        } else {
            0
        },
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
    let mode = if journal.is_some() { WRITE_MODE } else { 0 };
    handoff::send(
        &mut program.session,
        &mut program.data,
        channel,
        mode | queues as u64,
        &[],
    )?;
    let rights = Rights::READ.union(Rights::MAP);
    let queue = (memory, rights.union(Rights::WRITE));
    if let Some(journal) = journal {
        offer(
            program,
            channel,
            generation,
            [queue, (journal.handle, rights)],
        )?;
        handoff::send(
            &mut program.session,
            &mut program.data,
            channel,
            journal.acknowledged as u64,
            &[],
        )?;
    } else {
        offer(program, channel, generation, [queue])?;
    }
    Ok(Connection {
        process,
        channel,
        generation,
        queues,
    })
}

fn offer<const N: usize>(
    program: &mut BootProgram,
    channel: u64,
    generation: u64,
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
        handoff::send(
            &mut program.session,
            &mut program.data,
            channel,
            generation,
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

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (mode, []) = handoff::read(&mut session, &mut data, channel)?;
    let count = queue_count(mode & !WRITE_MODE)?;
    let (generation, memory, acknowledged) = if mode & WRITE_MODE != 0 {
        let (generation, [memory, journal]) = handoff::read(&mut session, &mut data, channel)?;
        session.map(0, journal, JOURNAL, JOURNAL_PAGES, 0)?;
        let (acknowledged, []) = handoff::read(&mut session, &mut data, channel)?;
        let acknowledged = usize::try_from(acknowledged).map_err(|_| Failure::Child)?;
        (generation, memory, Some(acknowledged))
    } else {
        let (generation, [memory]) = handoff::read(&mut session, &mut data, channel)?;
        (generation, memory, None)
    };
    if generation == 0 {
        return Err(Failure::Child);
    }
    session.map(0, memory, QUEUE, QUEUE_PAGES, flags::MAP_WRITE)?;
    let mut queues: [Option<Queue>; SHARDS] = core::array::from_fn(|_| None);
    let queues = &mut queues[..count];
    for (index, slot) in queues.iter_mut().enumerate() {
        *slot = Some(Queue::bind(&mut session, generation, index)?);
    }
    let replay = entry.argument() == BLOCK_REPLAY;
    if replay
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
    if let Some(acknowledged) = acknowledged {
        if replay {
            if acknowledged != BATCH {
                return Err(Failure::Child);
            }
            read_committed(&mut session, queues, 0..acknowledged)?;
            write(&mut session, queues, acknowledged..INTENTS, true)?;
            handoff::send(&mut session, &mut data, channel, INTENTS as u64, &[])?;
            read_committed(&mut session, queues, acknowledged..INTENTS)?;
        } else {
            if acknowledged != 0 {
                return Err(Failure::Child);
            }
            write(&mut session, queues, 0..BATCH, true)?;
            handoff::send(&mut session, &mut data, channel, BATCH as u64, &[])?;
            write(&mut session, queues, BATCH..INTENTS, false)?;
        }
    } else if replay {
        for index in 0..count {
            let queue = shard(queues, index)?;
            let posted = queue.submit(&mut session, Operation::Read(index as u64), true)?;
            queue.complete(&mut session, posted)?;
            queue.read_data(&[0; SECTOR_BYTES])?;
        }
    } else {
        shard(queues, count - 1)?.submit(
            &mut session,
            Operation::Read((count - 1) as u64),
            false,
        )?;
    }
    if replay {
        handoff::send(&mut session, &mut data, channel, COMPLETED, &[])
    } else {
        handoff::send(&mut session, &mut data, channel, SUBMITTED, &[])?;
        handoff::read::<0>(&mut session, &mut data, channel)?;
        Err(Failure::Child)
    }
}

fn write(
    session: &mut Session,
    queues: &mut [Option<Queue>],
    intents: Range<usize>,
    commit: bool,
) -> Result<(), Failure> {
    let end = intents.end;
    for index in intents {
        let (sector, payload) = read_intent(index);
        let queue = shard(queues, index)?;
        let wait = commit || index + 1 < end;
        let posted = queue.submit(session, Operation::Write(sector, &payload), wait)?;
        if wait {
            queue.complete(session, posted)?;
        }
    }
    if commit {
        let queue = shard(queues, 0)?;
        let posted = queue.submit(session, Operation::Flush, true)?;
        queue.complete(session, posted)?;
    }
    Ok(())
}

fn read_committed(
    session: &mut Session,
    queues: &mut [Option<Queue>],
    intents: Range<usize>,
) -> Result<(), Failure> {
    for index in intents {
        let (sector, expected) = read_intent(index);
        let queue = shard(queues, index)?;
        let posted = queue.submit(session, Operation::Read(sector), true)?;
        queue.complete(session, posted)?;
        queue.read_data(&expected)?;
    }
    Ok(())
}

fn journal_slot(index: usize) -> (Data, usize) {
    let page = JOURNAL + (index / BATCH * PAGE_BYTES) as u64;
    let offset = index % BATCH * (size_of::<u64>() + SECTOR_BYTES);
    (Data::mapped(page), offset)
}

fn read_intent(index: usize) -> (u64, [u8; SECTOR_BYTES]) {
    let (page, offset) = journal_slot(index);
    let mut sector = [0; size_of::<u64>()];
    let mut payload = [0; SECTOR_BYTES];
    page.read(offset, &mut sector);
    page.read(offset + sector.len(), &mut payload);
    (u64::from_le_bytes(sector), payload)
}

fn queue_count(count: u64) -> Result<usize, Failure> {
    usize::try_from(count)
        .ok()
        .filter(|count| (1..=SHARDS).contains(count))
        .ok_or(Failure::Child)
}

fn shard(queues: &mut [Option<Queue>], index: usize) -> Result<&mut Queue, Failure> {
    queues[index % queues.len()].as_mut().ok_or(Failure::Child)
}

fn queue_base(shard: usize) -> u64 {
    QUEUE + (shard * PAGES * PAGE_BYTES) as u64
}

fn inbound(shard: usize) -> Data {
    Data::mapped(queue_base(shard) + PAGE_BYTES as u64)
}
