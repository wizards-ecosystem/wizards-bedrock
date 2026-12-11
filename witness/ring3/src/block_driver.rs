use core::sync::atomic::{Ordering, fence};

use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::{BLOCK_BENCH, BLOCK_PENDING, BLOCK_REPLAY};
use native_abi::witness::block_bench;
use native_abi::witness::block_write::{
    BATCH, MAX_SAMPLE_MS, RECOVERIES, Recovery, payload, sector,
};
use native_abi::{PAGE_BYTES, Rights, wait, witness};
use virtio::block::queue::{PAGES, REQUESTS};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, PreparedChild, STACK_PAGES, Session};
use crate::handoff;
use crate::supervisor::{CHILD_FRAMES_PER_COLOUR, with_world, with_world_threads};

pub(super) mod bench;
mod queue;

use queue::{Operation, Queue, SECTOR_BYTES};

const QUEUE: u64 = 0x4000_0000;
const SHARDS: usize = 4;
const QUEUE_PAGES: u32 = (SHARDS * PAGES) as u32;
const JOURNAL: u64 = QUEUE + QUEUE_PAGES as u64 * PAGE_BYTES as u64;
const JOURNAL_PAGES: u32 = 2;
const WRITE_MODE: u64 = 1 << 32;
const SUBMITTED: u64 = 1;
const COMPLETED: u64 = 2;
const CUT: u64 = 1 << 63;
const FINISH: u64 = 0;
const RESTART_INTERVAL_NS: u64 = 1_000_000_000;
const NS_PER_MS: u64 = 1_000_000;
const INTENT_BYTES: usize = size_of::<u64>() + SECTOR_BYTES;

#[derive(Clone, Copy)]
struct Connection {
    process: u64,
    channel: u64,
    generation: u64,
    queues: usize,
}

impl Connection {
    fn replaces(self, previous: Self) -> bool {
        self.generation > previous.generation && self.queues == previous.queues
    }
}

pub(super) enum Outcome {
    Unavailable,
    ReadRestart,
    WriteRecovery(Recovery),
}

struct Journal {
    handle: u64,
    acknowledged: u16,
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
        Ok(Self {
            handle,
            acknowledged: 0,
        })
    }

    fn pending(&self) -> Result<u16, Failure> {
        self.acknowledged.checked_add(1).ok_or(Failure::Child)
    }

    fn prepare(&self) -> Result<u16, Failure> {
        let batch = self.pending()?;
        let mut page = journal_page(batch);
        for member in 0..BATCH {
            let offset = size_of::<u16>() + member * INTENT_BYTES;
            page.write(offset, &sector(batch, member).to_le_bytes());
            page.write(offset + size_of::<u64>(), &payload(batch, member));
        }
        page.write_u16(0, batch);
        fence(Ordering::Release);
        Ok(batch)
    }

    fn acknowledge(&mut self, program: &mut BootProgram, channel: u64) -> Result<(), Failure> {
        let through = self.pending()?;
        handoff::receive::<0>(
            &mut program.session,
            &mut program.data,
            channel,
            u64::from(through),
        )?;
        self.acknowledged = through;
        Ok(())
    }
}

fn create_queue(program: &mut BootProgram) -> Result<Option<(u64, bool)>, Failure> {
    match program.session.submit(Submission {
        second: 1,
        flags: flags::BLOCK_QUEUE,
        ..Submission::simple(Opcode::MemoryCreate, 0, u64::from(QUEUE_PAGES))
    }) {
        Ok(answer) => Ok(Some((answer.value, answer.extra == 1))),
        Err(Failure::Refused(Opcode::MemoryCreate, status::UNAVAILABLE)) => Ok(None),
        Err(failure) => Err(failure),
    }
}

pub(super) fn exercise(program: &mut BootProgram) -> Result<Outcome, Failure> {
    let Some((memory, writable)) = create_queue(program)? else {
        return Ok(Outcome::Unavailable);
    };
    program.session.map(0, memory, QUEUE, QUEUE_PAGES, 0)?;
    let outcome = if writable {
        let mut journal = Journal::create(&mut program.session)?;
        let recovery = exercise_writes(program, memory, &mut journal)?;
        close(program, journal.handle, JOURNAL, JOURNAL_PAGES)?;
        Outcome::WriteRecovery(recovery)
    } else {
        exercise_reads(program, memory)?;
        Outcome::ReadRestart
    };
    close(program, memory, QUEUE, QUEUE_PAGES)?;
    Ok(outcome)
}

pub(super) fn exercise_bench(program: &mut BootProgram) -> Result<u64, Failure> {
    let Some((memory, false)) = create_queue(program)? else {
        return Err(Failure::Child);
    };
    let sample = with_world_threads(
        program,
        CHILD_FRAMES_PER_COLOUR,
        block_bench::LANES as u32,
        |program, world| {
            let child = spawn(program, world, memory, BLOCK_BENCH, None, &mut None)?;
            let (kind, code) = program.wait(child.process)?;
            program.handle(Opcode::Close, child.channel)?;
            if kind == wait::EXITED && block_bench::decode(code).is_some() {
                Ok(code)
            } else {
                Err(Failure::Child)
            }
        },
    )?;
    program.handle(Opcode::Close, memory)?;
    Ok(sample)
}

fn exercise_reads(program: &mut BootProgram, memory: u64) -> Result<(), Failure> {
    let first = with_world(program, CHILD_FRAMES_PER_COLOUR, |program, world| {
        let first = spawn(program, world, memory, BLOCK_PENDING, None, &mut None)?;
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
        let replacement = spawn(program, world, memory, BLOCK_REPLAY, None, &mut None)?;
        if !replacement.replaces(first) {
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
            queue::verify_read_batch(shard)?;
        }
        Ok(())
    })
}

fn exercise_writes(
    program: &mut BootProgram,
    memory: u64,
    journal: &mut Journal,
) -> Result<Recovery, Failure> {
    let mut standby = None;
    let outcome = stream(program, memory, journal, &mut standby);
    if let Some(prepared) = standby {
        let released = program.discard_prepared(prepared);
        if outcome.is_ok() {
            released?;
        }
    }
    outcome
}

fn stream(
    program: &mut BootProgram,
    memory: u64,
    journal: &mut Journal,
    standby: &mut Option<PreparedChild>,
) -> Result<Recovery, Failure> {
    let mut previous = None;
    let mut killed_at = None;
    let mut milliseconds = [0; RECOVERIES];
    for cycle in 0..=RECOVERIES {
        let finished = cycle == RECOVERIES;
        let active = with_world(program, CHILD_FRAMES_PER_COLOUR, |program, world| {
            let mode = if previous.is_some() {
                BLOCK_REPLAY
            } else {
                BLOCK_PENDING
            };
            let active = spawn(program, world, memory, mode, Some(journal), standby)?;
            if let Some(old) = previous {
                if !active.replaces(old) {
                    return Err(Failure::Child);
                }
                journal.acknowledge(program, active.channel)?;
                let start = killed_at.ok_or(Failure::Child)?;
                let elapsed = now(&mut program.session)?
                    .checked_sub(start)
                    .ok_or(Failure::Child)?;
                milliseconds[cycle - 1] =
                    elapsed.div_ceil(NS_PER_MS).min(u64::from(MAX_SAMPLE_MS)) as u16;
            }
            if finished {
                issue(program, journal, active.channel, false)?;
                journal.acknowledge(program, active.channel)?;
                handoff::send(
                    &mut program.session,
                    &mut program.data,
                    active.channel,
                    FINISH,
                    &[],
                )?;
                if program.wait(active.process)? != (wait::EXITED, witness::AGREED) {
                    return Err(Failure::Child);
                }
            } else {
                *standby = Some(program.prepare_child(STACK_PAGES)?);
                let started = if let Some(killed) = killed_at {
                    killed
                } else {
                    now(&mut program.session)?
                };
                let cut = started.saturating_add(RESTART_INTERVAL_NS);
                while journal.acknowledged == 0 || now(&mut program.session)? < cut {
                    issue(program, journal, active.channel, false)?;
                    journal.acknowledge(program, active.channel)?;
                }
                let submitted = issue(program, journal, active.channel, true)?;
                handoff::receive::<0>(
                    &mut program.session,
                    &mut program.data,
                    active.channel,
                    u64::from(submitted),
                )?;
                killed_at = Some(now(&mut program.session)?);
            }
            Ok(active)
        })?;
        if !finished && program.wait(active.process)?.0 != wait::KILLED {
            return Err(Failure::Child);
        }
        program.handle(Opcode::Close, active.channel)?;
        previous = Some(active);
    }
    Ok(Recovery {
        batches: journal.acknowledged,
        milliseconds,
    })
}

fn issue(
    program: &mut BootProgram,
    journal: &Journal,
    channel: u64,
    cut: bool,
) -> Result<u16, Failure> {
    let batch = journal.prepare()?;
    let command = u64::from(batch) | if cut { CUT } else { 0 };
    handoff::send(
        &mut program.session,
        &mut program.data,
        channel,
        command,
        &[],
    )?;
    Ok(batch)
}

fn now(session: &mut Session) -> Result<u64, Failure> {
    Ok(session.simple(Opcode::Uptime, 0)?.value)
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
    standby: &mut Option<PreparedChild>,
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
    let child = Child {
        world,
        argument,
        stack_pages: STACK_PAGES,
        grants: None,
    };
    let (process, channel) = if let Some(prepared) = standby.take() {
        program.spawn_prepared(child, prepared)?
    } else {
        program.spawn_connected(child)?
    };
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
            u64::from(journal.acknowledged),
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

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (mode, []) = handoff::read(&mut session, &mut data, channel)?;
    let count = queue_count(mode & !WRITE_MODE)?;
    let (generation, memory, acknowledged) = if mode & WRITE_MODE != 0 {
        let (generation, [memory, journal]) = handoff::read(&mut session, &mut data, channel)?;
        session.map(0, journal, JOURNAL, JOURNAL_PAGES, 0)?;
        let (acknowledged, []) = handoff::read(&mut session, &mut data, channel)?;
        let acknowledged = u16::try_from(acknowledged).map_err(|_| Failure::Child)?;
        (generation, memory, Some(acknowledged))
    } else {
        let (generation, [memory]) = handoff::read(&mut session, &mut data, channel)?;
        (generation, memory, None)
    };
    if generation == 0 {
        return Err(Failure::Child);
    }
    session.map(0, memory, QUEUE, QUEUE_PAGES, flags::MAP_WRITE)?;
    if entry.argument() == BLOCK_BENCH {
        if count != block_bench::LANES || acknowledged.is_some() {
            return Err(Failure::Child);
        }
        return bench::measure(&mut session, generation);
    }
    let mut queues: [Option<Queue>; SHARDS] = core::array::from_fn(|_| None);
    let queues = &mut queues[..count];
    for (index, slot) in queues.iter_mut().enumerate() {
        *slot = Some(Queue::bind(&mut session, generation, index)?);
    }
    let replay = entry.argument() == BLOCK_REPLAY;
    if replay
        && !matches!(
            queue::notify(generation - 1, 0),
            Err(Failure::Refused(Opcode::VirtioBlockNotify, status::DENIED))
        )
    {
        return Err(Failure::Child);
    }
    if let Some(acknowledged) = acknowledged {
        if replay != (acknowledged != 0) {
            return Err(Failure::Child);
        }
        return run_writes(&mut session, &mut data, queues, channel, acknowledged)
            .map(|()| witness::AGREED);
    }
    if replay {
        let mut posted = [None; SHARDS];
        for (index, pending) in posted[..count].iter_mut().enumerate() {
            let requests = read_requests(index);
            *pending = Some(shard(queues, index)?.submit(&requests, true)?);
        }
        for (index, pending) in posted.into_iter().take(count).enumerate() {
            shard(queues, index)?.complete(pending.ok_or(Failure::Child)?)?;
        }
        handoff::send(&mut session, &mut data, channel, COMPLETED, &[]).map(|()| witness::AGREED)
    } else {
        let index = count - 1;
        shard(queues, index)?.submit(&read_requests(index), false)?;
        handoff::send(&mut session, &mut data, channel, SUBMITTED, &[])?;
        handoff::read::<0>(&mut session, &mut data, channel)?;
        Err(Failure::Child)
    }
}

fn read_requests(shard: usize) -> [Operation<'static>; REQUESTS] {
    core::array::from_fn(|member| Operation::Read((shard * REQUESTS + member) as u64))
}

fn run_writes(
    session: &mut Session,
    data: &mut Data,
    queues: &mut [Option<Queue>],
    channel: u64,
    mut acknowledged: u16,
) -> Result<(), Failure> {
    if acknowledged != 0 {
        read_committed(queues, acknowledged)?;
        acknowledged = acknowledged.checked_add(1).ok_or(Failure::Child)?;
        write_batch(queues, acknowledged, true)?;
        handoff::send(session, data, channel, u64::from(acknowledged), &[])?;
    }
    loop {
        let (command, []) = handoff::read(session, data, channel)?;
        if command == FINISH {
            return Ok(());
        }
        let batch = acknowledged.checked_add(1).ok_or(Failure::Child)?;
        if command & !CUT != u64::from(batch) {
            return Err(Failure::Child);
        }
        let commit = command & CUT == 0;
        write_batch(queues, batch, commit)?;
        handoff::send(session, data, channel, u64::from(batch), &[])?;
        if !commit {
            handoff::read::<0>(session, data, channel)?;
            return Err(Failure::Child);
        }
        acknowledged = batch;
    }
}

fn write_batch(queues: &mut [Option<Queue>], batch: u16, commit: bool) -> Result<(), Failure> {
    let page = read_batch(batch)?;
    for first in (0..BATCH).step_by(queues.len()) {
        let count = queues.len().min(BATCH - first);
        let wait = commit || first + count < BATCH;
        let mut posted = [None; SHARDS];
        for (index, slot) in posted[..count].iter_mut().enumerate() {
            let (sector, payload) = read_intent(&page, first + index);
            let queue = shard(queues, index)?;
            *slot = Some(queue.submit(&[Operation::Write(sector, &payload)], wait)?);
        }
        if wait {
            for (index, posted) in posted.into_iter().take(count).enumerate() {
                shard(queues, index)?.complete(posted.ok_or(Failure::Child)?)?;
            }
        }
    }
    if commit {
        let queue = shard(queues, 0)?;
        let posted = queue.submit(&[Operation::Flush], true)?;
        queue.complete(posted)?;
    }
    Ok(())
}

fn read_committed(queues: &mut [Option<Queue>], batch: u16) -> Result<(), Failure> {
    let page = read_batch(batch)?;
    for index in 0..BATCH {
        let (sector, expected) = read_intent(&page, index);
        let queue = shard(queues, index)?;
        let posted = queue.submit(&[Operation::Read(sector)], true)?;
        queue.complete(posted)?;
        queue.read_data(posted, 0, &expected)?;
    }
    Ok(())
}

fn journal_page(batch: u16) -> Data {
    Data::mapped(JOURNAL + u64::from(batch % JOURNAL_PAGES as u16) * PAGE_BYTES as u64)
}

fn read_batch(batch: u16) -> Result<Data, Failure> {
    let page = journal_page(batch);
    fence(Ordering::Acquire);
    if page.read_u16(0) != batch {
        return Err(Failure::Child);
    }
    Ok(page)
}

fn read_intent(page: &Data, member: usize) -> (u64, [u8; SECTOR_BYTES]) {
    let offset = size_of::<u16>() + member * INTENT_BYTES;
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
