use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use native_abi::ring::{Opcode, Submission, flags};
use native_abi::witness::block_bench::{self, LANES, ROUNDS, WARMUP_ROUNDS};
use native_abi::{PAGE_BYTES, witness};
use virtio::block::queue::PAIRS;

use super::queue::{Queue, SECTOR_BYTES, uptime};
use super::read_requests;
use crate::boot_program::{Failure, STACK_PAGES, Session};

const STACK_BASE: u64 = 0x4010_0000;
const WAIT_NS: u64 = 30_000_000_000;
const POLL_NS: u64 = 1_000_000;
const FAILED: u64 = u64::MAX;

static LANES_STATE: [Lane; LANES] = [const {
    Lane {
        addresses: [const { AtomicU64::new(0) }; PAIRS * 2],
        finished: AtomicU64::new(0),
    }
}; LANES];
static GENERATION: AtomicU64 = AtomicU64::new(0);
static READY: AtomicUsize = AtomicUsize::new(0);
static START: AtomicBool = AtomicBool::new(false);

struct Lane {
    addresses: [AtomicU64; PAIRS * 2],
    finished: AtomicU64,
}

pub(super) fn measure(session: &mut Session, generation: u64) -> Result<u64, Failure> {
    let mut first = Queue::bind(session, generation, 0)?;
    for (index, lane) in LANES_STATE.iter().enumerate().skip(1) {
        let addresses = Queue::addresses(session, generation, index)?;
        for (slot, &address) in lane.addresses.iter().zip(addresses.as_flattened()) {
            slot.store(address, Ordering::Relaxed);
        }
    }
    GENERATION.store(generation, Ordering::Release);
    let stack_bytes = u64::from(STACK_PAGES) * PAGE_BYTES as u64;
    let pages = STACK_PAGES * (LANES as u32 - 1);
    let stack = session
        .submit(Submission::simple(
            Opcode::MemoryCreate,
            0,
            u64::from(pages),
        ))?
        .value;
    session.map(0, stack, STACK_BASE, pages, flags::MAP_WRITE)?;
    for index in 1..LANES {
        session.submit(Submission {
            offset: STACK_BASE + index as u64 * stack_bytes,
            second: index as u64,
            ..Submission::simple(Opcode::ThreadCreate, 0, crate::thread_entry())
        })?;
    }
    read(&mut first, 0, WARMUP_ROUNDS)?;
    wait(session, || READY.load(Ordering::Acquire) == LANES - 1)?;
    if LANES_STATE[1..]
        .iter()
        .any(|lane| lane.finished.load(Ordering::Acquire) == FAILED)
    {
        return Err(Failure::Child);
    }
    let start = uptime()?;
    START.store(true, Ordering::Release);
    let mut finished = read(&mut first, 0, ROUNDS)?;
    wait(session, || {
        LANES_STATE[1..]
            .iter()
            .all(|lane| lane.finished.load(Ordering::Acquire) != 0)
    })?;
    for lane in &LANES_STATE[1..] {
        let end = lane.finished.load(Ordering::Acquire);
        if end == FAILED {
            return Err(Failure::Child);
        }
        finished = finished.max(end);
    }
    finished
        .checked_sub(start)
        .and_then(block_bench::encode)
        .ok_or(Failure::Child)
}

fn run_worker(index: usize) -> Result<u64, Failure> {
    let generation = GENERATION.load(Ordering::Acquire);
    let lane = LANES_STATE
        .get(index)
        .filter(|_| index != 0)
        .ok_or(Failure::Child)?;
    let addresses = core::array::from_fn(|pair| {
        [
            lane.addresses[pair * 2].load(Ordering::Relaxed),
            lane.addresses[pair * 2 + 1].load(Ordering::Relaxed),
        ]
    });
    let mut queue = Queue::new(addresses, generation, index);
    let warmed = read(&mut queue, index, WARMUP_ROUNDS);
    if warmed.is_err() {
        lane.finished.store(FAILED, Ordering::Release);
    }
    READY.fetch_add(1, Ordering::Release);
    warmed?;
    while !START.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    let result = read(&mut queue, index, ROUNDS);
    lane.finished.store(
        result.as_ref().copied().unwrap_or(FAILED),
        Ordering::Release,
    );
    result
}

pub(crate) fn thread(argument: u64) -> u64 {
    match run_worker(argument as usize) {
        Ok(_) => witness::AGREED,
        Err(failure) => failure.exit_status(),
    }
}

fn read(queue: &mut Queue, index: usize, rounds: usize) -> Result<u64, Failure> {
    let requests = read_requests(index);
    for _ in 0..rounds {
        let posted = queue.submit(&requests, true)?;
        queue.complete(posted)?;
        for member in 0..requests.len() {
            queue.read_data(posted, member, &[0; SECTOR_BYTES])?;
        }
    }
    uptime()
}

fn wait(session: &mut Session, ready: impl Fn() -> bool) -> Result<(), Failure> {
    let deadline = uptime()?.saturating_add(WAIT_NS);
    while !ready() {
        if uptime()? >= deadline {
            return Err(Failure::Child);
        }
        session.submit(Submission::simple(Opcode::Timer, 0, POLL_NS))?;
    }
    Ok(())
}
