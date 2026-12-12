use core::sync::atomic::{Ordering, fence};

use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::{BLOCK_BENCH, BLOCK_PENDING, BLOCK_REPLAY};
use native_abi::witness::block_bench;
use native_abi::witness::block_write::{
    BATCH, MAX_SAMPLE_MS, RECOVERIES, Recovery, payload, sector,
};
use native_abi::{PAGE_BYTES, Rights, wait, witness};
use virtio::block::queue::{PAGES, PAIRS, REQUESTS};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::supervisor::{
    CHILD_FRAMES_PER_COLOUR, create_world, retire_world, with_world, with_world_threads,
};

pub(super) mod bench;
mod durable;
mod queue;

use queue::{Operation, Queue, SECTOR_BYTES};

const QUEUE: u64 = 0x4000_0000;
const SHARDS: usize = 4;
const QUEUE_PAGES: u32 = (SHARDS * PAGES) as u32;
const JOURNAL: u64 = QUEUE + QUEUE_PAGES as u64 * PAGE_BYTES as u64;
const JOURNAL_PAGES: u32 = 2;
// A durable driver holds a journal image across nested manifest, hash and queue operations.
const DURABLE_STACK_PAGES: u32 = 8;
const WRITE_MODE: u64 = 1 << 32;
const CHECK_FOREIGN_MAPPING: u64 = 1 << 33;
const SUBMITTED: u64 = 1;
const COMPLETED: u64 = 2;
const CUT_SHIFT: u32 = 62;
const COMMITTED: u64 = 1 << 61;
const FOUND_RECEIPT: u64 = 1 << 60;
const FINISH: u64 = 0;
const RESTART_INTERVAL_NS: u64 = 1_000_000_000;
const NS_PER_MS: u64 = 1_000_000;
const INTENT_BYTES: usize = size_of::<u64>() + SECTOR_BYTES;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Cut {
    None,
    Data,
    Receipt,
    Committed,
}

impl Cut {
    fn from_command(command: u64) -> Self {
        [Self::None, Self::Data, Self::Receipt, Self::Committed][(command >> CUT_SHIFT) as usize]
    }

    fn tag(self) -> u64 {
        (self as u64) << CUT_SHIFT
    }

    fn expected_receipt(self) -> Option<bool> {
        match self {
            Self::None | Self::Data => Some(false),
            Self::Receipt => None,
            Self::Committed => Some(true),
        }
    }
}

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

const STATE_OFFSET: usize = size_of::<u16>() + BATCH * INTENT_BYTES;
const STATE_BYTES: usize = 32;
const RESUME_BYTES: usize = 4 + STATE_BYTES;
const WRITE_GRANT_BYTES: usize = size_of::<u64>() + size_of::<u16>();

// The driver checkpoints opaque bytes. Only the client knows the transition for each receipt.
fn advance(state: [u8; STATE_BYTES], batch: u16) -> [u8; STATE_BYTES] {
    let mut transition = [0; STATE_BYTES + 2];
    transition[..STATE_BYTES].copy_from_slice(&state);
    transition[STATE_BYTES..].copy_from_slice(&batch.to_le_bytes());
    bedrock_sha256::digest(&transition)
}

struct Journal {
    handle: u64,
    acknowledged: u16,
    state: [u8; STATE_BYTES],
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
            state: [0; STATE_BYTES],
        })
    }

    fn resume(&mut self, program: &mut BootProgram, channel: u64) -> Result<u16, Failure> {
        let (message, []) = handoff::read_packet::<RESUME_BYTES, 0>(
            &mut program.session,
            &mut program.data,
            channel,
        )?;
        let through = u16::from_le_bytes([message[0], message[1]]);
        self.acknowledged = u16::from_le_bytes([message[2], message[3]]);
        if self.acknowledged > through {
            return Err(Failure::Child);
        }
        self.state.copy_from_slice(&message[4..]);
        while self.acknowledged < through {
            self.acknowledged = self.pending()?;
            self.state = advance(self.state, self.acknowledged);
        }
        Ok(through)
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
        page.write(STATE_OFFSET, &advance(self.state, batch));
        page.write_u16(0, batch);
        fence(Ordering::Release);
        Ok(batch)
    }

    fn acknowledge(
        &mut self,
        program: &mut BootProgram,
        channel: u64,
        cut: Cut,
    ) -> Result<(), Failure> {
        let through = self.pending()?;
        let (answer, []) = handoff::read(&mut program.session, &mut program.data, channel)?;
        let found = answer & FOUND_RECEIPT != 0;
        if answer & !FOUND_RECEIPT != COMMITTED | u64::from(through)
            || cut
                .expected_receipt()
                .is_some_and(|expected| expected != found)
        {
            return Err(Failure::Child);
        }
        journal_page(through).read(STATE_OFFSET, &mut self.state);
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
            let child = spawn(program, world, memory, BLOCK_BENCH)?;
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

struct Writer {
    world: u64,
    process: u64,
    channel: u64,
}

impl Writer {
    fn start(program: &mut BootProgram, argument: u64) -> Result<Self, Failure> {
        let world = create_world(program, CHILD_FRAMES_PER_COLOUR, 1)?;
        let result = program.spawn_connected(Child {
            world,
            argument,
            stack_pages: DURABLE_STACK_PAGES,
            grants: None,
        });
        match result {
            Ok((process, channel)) => Ok(Self {
                world,
                process,
                channel,
            }),
            Err(error) => {
                let _ = retire_world(program, world);
                Err(error)
            }
        }
    }

    fn retire(self, program: &mut BootProgram) -> Result<(), Failure> {
        let retired = retire_world(program, self.world);
        let closed = program.handle(Opcode::Close, self.channel);
        retired?;
        closed?;
        Ok(())
    }
}

fn exercise_writes(
    program: &mut BootProgram,
    memory: u64,
    journal: &mut Journal,
) -> Result<Recovery, Failure> {
    let mut standby = Some(Writer::start(program, BLOCK_PENDING)?);
    let result = stream(program, memory, journal, &mut standby);
    if let Some(unused) = standby {
        let process = unused.process;
        unused.retire(program)?;
        program.wait(process)?;
    }
    result
}

fn stream(
    program: &mut BootProgram,
    memory: u64,
    journal: &mut Journal,
    standby: &mut Option<Writer>,
) -> Result<Recovery, Failure> {
    let mut previous = None;
    let mut resumed = 0;
    let mut killed_at = None;
    let mut milliseconds = [0; RECOVERIES];
    let cuts: [Cut; RECOVERIES] = [Cut::Data, Cut::Receipt, Cut::Committed];
    for cycle in 0..=RECOVERIES {
        let finished = cycle == RECOVERIES;
        let writer = standby.take().ok_or(Failure::Child)?;
        let outcome = (|| {
            let active = connect(
                program,
                writer.world,
                memory,
                writer.process,
                writer.channel,
                Some(journal),
            )?;
            if let Some(old) = previous {
                if !active.replaces(old) {
                    return Err(Failure::Child);
                }
                journal.acknowledge(program, active.channel, cuts[cycle - 1])?;
                let start = killed_at.ok_or(Failure::Child)?;
                let elapsed = now(&mut program.session)?
                    .checked_sub(start)
                    .ok_or(Failure::Child)?;
                milliseconds[cycle - 1] =
                    elapsed.div_ceil(NS_PER_MS).min(u64::from(MAX_SAMPLE_MS)) as u16;
            } else {
                resumed = journal.resume(program, active.channel)?;
            }
            if finished {
                issue(program, journal, active.channel, Cut::None)?;
                journal.acknowledge(program, active.channel, Cut::None)?;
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
                // The standby holds only a bootstrap endpoint until the old driver retires.
                *standby = Some(Writer::start(program, BLOCK_REPLAY)?);
                let started = if let Some(killed) = killed_at {
                    killed
                } else {
                    now(&mut program.session)?
                };
                let cut = started.saturating_add(RESTART_INTERVAL_NS);
                let baseline = journal.acknowledged;
                while journal.acknowledged == baseline || now(&mut program.session)? < cut {
                    issue(program, journal, active.channel, Cut::None)?;
                    journal.acknowledge(program, active.channel, Cut::None)?;
                }
                let cut = cuts[cycle];
                let submitted = issue(program, journal, active.channel, cut)?;
                handoff::receive::<0>(
                    &mut program.session,
                    &mut program.data,
                    active.channel,
                    cut.tag() | u64::from(submitted),
                )?;
                killed_at = Some(now(&mut program.session)?);
            }
            Ok(active)
        })();
        let retired = writer.retire(program);
        let active = outcome?;
        retired?;
        if !finished && program.wait(active.process)?.0 != wait::KILLED {
            return Err(Failure::Child);
        }
        previous = Some(active);
    }
    Ok(Recovery {
        resumed,
        batches: journal.acknowledged,
        milliseconds,
    })
}

fn issue(
    program: &mut BootProgram,
    journal: &Journal,
    channel: u64,
    cut: Cut,
) -> Result<u16, Failure> {
    let batch = journal.prepare()?;
    let command = cut.tag() | u64::from(batch);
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
) -> Result<Connection, Failure> {
    let (process, channel) = program.spawn_connected(Child {
        world,
        argument,
        stack_pages: STACK_PAGES,
        grants: None,
    })?;
    connect(program, world, memory, process, channel, None)
}

fn connect(
    program: &mut BootProgram,
    world: u64,
    memory: u64,
    process: u64,
    channel: u64,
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
    if generation == 1 {
        verify_foreign_mapping_denied(program, memory)?;
    }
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
        let mut grant = [0; WRITE_GRANT_BYTES];
        let (generation, acknowledged) = grant.split_at_mut(size_of::<u64>());
        generation.copy_from_slice(&attached.value.to_le_bytes());
        acknowledged.copy_from_slice(&journal.acknowledged.to_le_bytes());
        handoff::offer_packet(program, channel, &grant, [queue, (journal.handle, rights)])?;
    } else {
        handoff::offer(program, channel, generation, [queue])?;
    }
    Ok(Connection {
        process,
        channel,
        generation,
        queues,
    })
}

fn verify_foreign_mapping_denied(program: &mut BootProgram, memory: u64) -> Result<(), Failure> {
    with_world(program, CHILD_FRAMES_PER_COLOUR, |program, world| {
        let (process, channel) = program.spawn_connected(Child {
            world,
            argument: BLOCK_PENDING,
            stack_pages: STACK_PAGES,
            grants: None,
        })?;
        let rights = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
        handoff::send(
            &mut program.session,
            &mut program.data,
            channel,
            CHECK_FOREIGN_MAPPING,
            &[],
        )?;
        handoff::offer(program, channel, 0, [(memory, rights)])?;
        if program.wait(process)? != (wait::EXITED, witness::AGREED) {
            return Err(Failure::Child);
        }
        program.handle(Opcode::Close, channel).map(|_| ())
    })
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (mode, []) = handoff::read(&mut session, &mut data, channel)?;
    if mode == CHECK_FOREIGN_MAPPING {
        let (_, [memory]) = handoff::read(&mut session, &mut data, channel)?;
        return match session.map(0, memory, QUEUE, QUEUE_PAGES, flags::MAP_WRITE) {
            Err(Failure::Refused(Opcode::Map, status::DENIED)) => Ok(witness::AGREED),
            _ => Err(Failure::Child),
        };
    }
    let count = queue_count(mode & !WRITE_MODE)?;
    let (generation, memory, acknowledged) = if mode & WRITE_MODE != 0 {
        let (grant, [memory, journal]) =
            handoff::read_packet::<WRITE_GRANT_BYTES, 2>(&mut session, &mut data, channel)?;
        let (generation, acknowledged) = grant.split_at(size_of::<u64>());
        let generation = u64::from_le_bytes(generation.try_into().map_err(|_| Failure::Child)?);
        let acknowledged = u16::from_le_bytes(acknowledged.try_into().map_err(|_| Failure::Child)?);
        session.map(0, journal, JOURNAL, JOURNAL_PAGES, 0)?;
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
    match count {
        1 => Queue::bind_many::<PAIRS>(&mut session, generation, queues)?,
        2 => Queue::bind_many::<{ 2 * PAIRS }>(&mut session, generation, queues)?,
        3 => Queue::bind_many::<{ 3 * PAIRS }>(&mut session, generation, queues)?,
        4 => Queue::bind_many::<{ 4 * PAIRS }>(&mut session, generation, queues)?,
        _ => return Err(Failure::Child),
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
        return durable::run(&mut session, &mut data, queues, channel, acknowledged)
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

fn journal_page(batch: u16) -> Data {
    Data::mapped(JOURNAL + u64::from(batch % JOURNAL_PAGES as u16) * PAGE_BYTES as u64)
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
