use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::supervisor::{CHILD_FRAMES_PER_COLOUR, service, with_world_threads};
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::NVME_DRIVER;
use native_abi::witness::nvme::{
    self, BATCH, DRIVER_AGREED, LANES, ROUNDS, WARMUP_ROUNDS, start, verify,
};
use native_abi::{Call, PAGE_BYTES, Rights, wait, witness};
use witness_rt::{Data, Entry};

const PAGES: u64 = 0x4000_0000;
const STACKS: u64 = 0x4010_0000;
const FAILED: u64 = u64::MAX;

static GENERATIONS: [AtomicU64; LANES] = [const { AtomicU64::new(0) }; LANES];
static FINISHED: [AtomicU64; LANES] = [const { AtomicU64::new(0) }; LANES];
static READY: AtomicUsize = AtomicUsize::new(0);
static START: AtomicBool = AtomicBool::new(false);
static MEASURE: AtomicBool = AtomicBool::new(false);

pub(super) fn exercise(program: &mut BootProgram) -> Result<u64, Failure> {
    let mut memory = [0; LANES];
    for slot in &mut memory {
        *slot = program
            .session
            .submit(Submission {
                second: 1,
                flags: flags::NVME_QUEUE,
                ..Submission::simple(Opcode::MemoryCreate, 0, BATCH as u64)
            })?
            .value;
    }
    let mut previous = [0; LANES];
    let mut sample = 0;
    for measure in [false, true] {
        let (_, before) = service(program, 0)?;
        let (process, channel, charged) = with_world_threads(
            program,
            CHILD_FRAMES_PER_COLOUR,
            LANES as u32 + 1,
            |program, world| {
                let (process, channel) = program.spawn_connected(Child {
                    world,
                    argument: NVME_DRIVER,
                    stack_pages: STACK_PAGES,
                    grants: None,
                })?;
                let mut sectors_per_round = 0;
                for (index, &pages) in memory.iter().enumerate() {
                    let first = start(index);
                    let grant = program.session.submit(Submission {
                        second: pages,
                        length: index as u32,
                        offset: first + BATCH as u64 + 1,
                        ..Submission::about(Opcode::NvmeAttach, 0, world, first)
                    })?;
                    if grant.value <= previous[index] || !matches!(grant.extra, 512 | 4096) {
                        return Err(Failure::Child);
                    }
                    previous[index] = grant.value;
                    sectors_per_round += grant.extra * BATCH as u64 / 512;
                    handoff::offer(
                        program,
                        channel,
                        grant.value,
                        [(pages, Rights::READ.union(Rights::MAP))],
                    )?;
                }
                handoff::send(
                    &mut program.session,
                    &mut program.data,
                    channel,
                    u64::from(measure),
                    &[],
                )?;
                let (verdict, []) =
                    handoff::read(&mut program.session, &mut program.data, channel)?;
                if measure {
                    if witness::block_bench::decode(verdict).is_none()
                        || program.wait(process)? != (wait::EXITED, DRIVER_AGREED)
                    {
                        return Err(Failure::Child);
                    }
                    sample = verdict;
                } else if verdict != DRIVER_AGREED {
                    return Err(Failure::Child);
                }
                let rounds = WARMUP_ROUNDS + if measure { ROUNDS } else { 2 };
                let expected = sectors_per_round * rounds as u64;
                if service(program, world)?.1 != expected {
                    return Err(Failure::Child);
                }
                Ok((process, channel, expected))
            },
        )?;
        if !measure && program.wait(process)?.0 != wait::KILLED {
            return Err(Failure::Child);
        }
        program.handle(Opcode::Close, channel)?;
        if service(program, 0)?.1.checked_sub(before) != Some(charged) {
            return Err(Failure::Child);
        }
    }
    for pages in memory {
        program.handle(Opcode::Close, pages)?;
    }
    Ok(sample)
}

fn address(lane: usize, page: usize) -> u64 {
    PAGES + ((lane * BATCH + page) * PAGE_BYTES) as u64
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    for (index, slot) in GENERATIONS.iter().enumerate() {
        let (generation, [pages]) = handoff::read(&mut session, &mut data, channel)?;
        session.map(0, pages, address(index, 0), BATCH as u32, 0)?;
        slot.store(generation, Ordering::Release);
    }
    let (measure, []) = handoff::read(&mut session, &mut data, channel)?;
    MEASURE.store(measure == 1, Ordering::Release);
    let count = STACK_PAGES * LANES as u32;
    let stack = session
        .submit(Submission::simple(
            Opcode::MemoryCreate,
            0,
            u64::from(count),
        ))?
        .value;
    session.map(0, stack, STACKS, count, flags::MAP_WRITE)?;
    for (index, generation) in GENERATIONS.iter().enumerate() {
        session.submit(Submission {
            handle: generation.load(Ordering::Acquire),
            length: index as u32,
            offset: STACKS + (index + 1) as u64 * u64::from(STACK_PAGES) * PAGE_BYTES as u64,
            second: nvme::WORKER + index as u64,
            flags: flags::NVME_SHARD,
            ..Submission::simple(Opcode::ThreadCreate, 0, crate::thread_entry())
        })?;
    }
    await_workers(&mut session, || READY.load(Ordering::Acquire) == LANES)?;
    let begin = uptime();
    START.store(true, Ordering::Release);
    await_workers(&mut session, || {
        FINISHED.iter().all(|end| end.load(Ordering::Acquire) != 0)
    })?;
    let last = FINISHED
        .iter()
        .map(|end| end.load(Ordering::Acquire))
        .max()
        .ok_or(Failure::Child)?;
    if last == FAILED {
        return Err(Failure::Child);
    }
    if measure == 0 {
        handoff::send(&mut session, &mut data, channel, DRIVER_AGREED, &[])?;
        handoff::read::<0>(&mut session, &mut data, channel)?;
        return Err(Failure::Child);
    }
    let sample = last
        .checked_sub(begin)
        .and_then(witness::block_bench::encode)
        .ok_or(Failure::Child)?;
    handoff::send(&mut session, &mut data, channel, sample, &[])?;
    Ok(DRIVER_AGREED)
}

fn uptime() -> u64 {
    witness_rt::call(Call::Uptime, 0)
}

fn await_workers(session: &mut Session, ready: impl Fn() -> bool) -> Result<(), Failure> {
    let deadline = uptime().saturating_add(60_000_000_000);
    let mut delay = 1_000_000;
    while !ready() {
        if uptime() >= deadline {
            return Err(Failure::Child);
        }
        session.submit(Submission::simple(Opcode::Timer, 0, delay))?;
        delay = (2 * delay).min(32_000_000);
    }
    Ok(())
}

pub(super) fn thread(index: usize) -> u64 {
    let generation = GENERATIONS[index].load(Ordering::Acquire);
    let first = start(index);
    let batch = |generation, lba| {
        witness_rt::call_with(Call::NvmeReadBatch, [generation, index as u64, lba, 0, 0])
    };
    let refused = (-i64::from(status::DENIED)) as u64;
    let bounded = generation != 0
        && batch(generation - 1, first) == refused
        && batch(generation, first - 1) == refused
        && batch(generation, first + 2) == refused
        && batch(generation, u64::MAX) == refused;
    let read = |rounds: usize| {
        for round in 0..rounds {
            let lba = first + (round & 1) as u64;
            let bytes = batch(generation, lba);
            if !matches!(bytes, 512 | 4096)
                || !verify(lba, bytes as u32, |page, at, into| {
                    Data::mapped(address(index, page)).read(at, into);
                    true
                })
            {
                return false;
            }
        }
        true
    };
    let ready = bounded && read(WARMUP_ROUNDS);
    READY.fetch_add(1, Ordering::Release);
    while !START.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let rounds = if MEASURE.load(Ordering::Acquire) {
        ROUNDS
    } else {
        2
    };
    let ok = ready && read(rounds);
    FINISHED[index].store(if ok { uptime() } else { FAILED }, Ordering::Release);
    if ok {
        witness::AGREED
    } else {
        Failure::Child.exit_status()
    }
}
