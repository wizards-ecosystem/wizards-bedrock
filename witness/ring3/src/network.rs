use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::NETWORK;
use native_abi::witness::network::{self, BATCH, LANES, ROUNDS};
use native_abi::{Call, PAGE_BYTES, Rights, wait, witness};
use virtio::net::{CompletionSignal, Direction, ExchangeError, PAGES, PAIRS, Pair};
use virtio::split::{self, Memory};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::supervisor::{CHILD_FRAMES_PER_COLOUR, with_world_threads};

const MAPPED: u64 = 0x4000_0000;
const STACK_BASE: u64 = 0x4010_0000;
const IO_TIMEOUT_NS: u64 = 5_000_000_000;
const CONTROL_TIMEOUT_NS: u64 = 30_000_000_000;
const POLL_NS: u64 = 1_000_000;
const FAILED: u64 = u64::MAX;

static WORKERS: [Worker; LANES] = [const {
    Worker {
        addresses: [const { AtomicU64::new(0) }; PAIRS * 2],
        finished: AtomicU64::new(0),
    }
}; LANES];
static GENERATION: AtomicU64 = AtomicU64::new(0);
static FIRST: AtomicUsize = AtomicUsize::new(0);
static READY: AtomicUsize = AtomicUsize::new(0);
static START: AtomicBool = AtomicBool::new(false);

struct Worker {
    addresses: [AtomicU64; PAIRS * 2],
    finished: AtomicU64,
}

pub(super) fn exercise(program: &mut BootProgram, bench: bool) -> Result<u64, Failure> {
    let lanes = if bench { LANES } else { 1 };
    let memory = program
        .session
        .submit(Submission {
            second: 1,
            flags: flags::NETWORK_QUEUE,
            ..Submission::simple(Opcode::MemoryCreate, 0, (PAGES * lanes) as u64)
        })?
        .value;
    let mut previous = 0;
    let mut verdict = network::SUPERVISOR_AGREED;
    for connection in 0..ROUNDS {
        let first = match (bench, connection) {
            (true, 0) => network::FENCED_START,
            (true, _) => network::RECONNECT,
            (false, _) => connection,
        };
        let (generation, process, channel) = with_world_threads(
            program,
            CHILD_FRAMES_PER_COLOUR,
            (lanes + 1) as u32,
            |program, world| {
                let attached = program.session.submit(Submission {
                    second: memory,
                    ..Submission::about(Opcode::VirtioNetworkAttach, 0, world, 0)
                })?;
                let generation = attached.value;
                if attached.extra != lanes as u64 || generation <= previous {
                    return Err(Failure::Child);
                }
                let (process, channel) = program.spawn_connected(Child {
                    world,
                    argument: NETWORK,
                    stack_pages: STACK_PAGES,
                    grants: None,
                })?;
                let rights = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
                handoff::offer(program, channel, generation, [(memory, rights)])?;
                handoff::send(
                    &mut program.session,
                    &mut program.data,
                    channel,
                    first as u64,
                    &[],
                )?;
                if first == network::FENCED_START {
                    let (sample, []) =
                        handoff::read(&mut program.session, &mut program.data, channel)?;
                    if network::decode_sample(sample).is_none() {
                        return Err(Failure::Child);
                    }
                    verdict = sample;
                } else if program.wait(process)? != (wait::EXITED, network::DRIVER_AGREED) {
                    return Err(Failure::Child);
                }
                Ok((generation, process, channel))
            },
        )?;
        if first == network::FENCED_START && program.wait(process)?.0 != wait::KILLED {
            return Err(Failure::Child);
        }
        program.handle(Opcode::Close, channel)?;
        previous = generation;
    }
    program.handle(Opcode::Close, memory)?;
    Ok(verdict)
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (generation, [memory]) = handoff::read(&mut session, &mut data, channel)?;
    let (first, []) = handoff::read(&mut session, &mut data, channel)?;
    if !(first < ROUNDS as u64
        || first == network::FENCED_START as u64
        || first == network::RECONNECT as u64)
        || generation == 0
    {
        return Err(Failure::Child);
    }
    let first = first as usize;
    let lanes = if first < ROUNDS { 1 } else { LANES };
    session.map(0, memory, MAPPED, (PAGES * lanes) as u32, flags::MAP_WRITE)?;

    for (shard, lane) in WORKERS.iter().take(lanes).enumerate() {
        let requests: [Submission; PAIRS] = core::array::from_fn(|pair| Submission {
            offset: pair as u64,
            length: shard as u32,
            ..Submission::simple(Opcode::VirtioNetworkQueue, 0, generation)
        });
        for (slots, answer) in lane
            .addresses
            .chunks_exact(2)
            .zip(session.submit_batch(requests)?)
        {
            slots[0].store(answer.value, Ordering::Relaxed);
            slots[1].store(answer.extra, Ordering::Relaxed);
        }
    }
    if witness_rt::call_with(Call::NetworkNotify, [generation - 1, 0, 0, 0, 0]).cast_signed()
        != -i64::from(status::DENIED)
    {
        return Err(Failure::Child);
    }
    FIRST.store(first, Ordering::Relaxed);
    GENERATION.store(generation, Ordering::Release);
    let stack = session
        .submit(Submission::simple(
            Opcode::MemoryCreate,
            0,
            u64::from(STACK_PAGES) * lanes as u64,
        ))?
        .value;
    session.map(
        0,
        stack,
        STACK_BASE,
        STACK_PAGES * lanes as u32,
        flags::MAP_WRITE,
    )?;
    for shard in 0..lanes {
        session.submit(Submission {
            handle: generation,
            offset: STACK_BASE + (shard + 1) as u64 * u64::from(STACK_PAGES) * PAGE_BYTES as u64,
            second: network::WORKER + shard as u64,
            length: shard as u32,
            flags: flags::NETWORK_SHARD,
            ..Submission::simple(Opcode::ThreadCreate, 0, crate::thread_entry())
        })?;
    }
    await_workers(&mut session, || READY.load(Ordering::Acquire) == lanes)?;
    let start = uptime();
    START.store(true, Ordering::Release);
    await_workers(&mut session, || {
        WORKERS[..lanes]
            .iter()
            .all(|lane| lane.finished.load(Ordering::Acquire) != 0)
    })?;
    let mut finished = start;
    for lane in &WORKERS[..lanes] {
        let time = lane.finished.load(Ordering::Acquire);
        if time == FAILED {
            return Err(Failure::Child);
        }
        finished = finished.max(time);
    }
    if first == network::FENCED_START {
        let sample = finished
            .checked_sub(start)
            .and_then(network::encode_sample)
            .ok_or(Failure::Child)?;
        handoff::send(&mut session, &mut data, channel, sample, &[])?;
        handoff::read::<0>(&mut session, &mut data, channel)?;
        return Err(Failure::Child);
    }
    Ok(network::DRIVER_AGREED)
}

pub(super) fn thread(shard: usize) -> u64 {
    let lane = &WORKERS[shard];
    let generation = GENERATION.load(Ordering::Acquire);
    let first = FIRST.load(Ordering::Relaxed);
    let addresses = core::array::from_fn(|pair| {
        [
            lane.addresses[2 * pair].load(Ordering::Relaxed),
            lane.addresses[2 * pair + 1].load(Ordering::Relaxed),
        ]
    });
    let mut pair = Pair::new(addresses);
    let mut pages = Pages(shard);
    let mut signal = Signal {
        generation,
        shard,
        deadline: 0,
    };
    let (warmup, samples) = if first == network::FENCED_START {
        (network::WARMUP, network::SAMPLES)
    } else {
        (0, 1)
    };
    let warmed = batches(&mut pair, &mut pages, &mut signal, first..first + warmup);
    READY.fetch_add(1, Ordering::Release);
    let result = warmed.and_then(|_| {
        while !START.load(Ordering::Acquire) {
            core::hint::spin_loop();
        }
        let first_sample = first + warmup;
        let finished = batches(
            &mut pair,
            &mut pages,
            &mut signal,
            first_sample..first_sample + samples,
        )?;
        if first == network::FENCED_START {
            pair.post_receive(&mut pages, BATCH, &mut signal)
                .map_err(exchange_failure)?;
        }
        Ok(finished)
    });
    lane.finished.store(
        result.as_ref().copied().unwrap_or(FAILED),
        Ordering::Release,
    );
    match result {
        Ok(_) => witness::AGREED,
        Err(failure) => failure.exit_status(),
    }
}

fn batches(
    pair: &mut Pair,
    pages: &mut Pages,
    signal: &mut Signal,
    rounds: core::ops::Range<usize>,
) -> Result<u64, Failure> {
    let shard = signal.shard;
    for round in rounds {
        let frame = |member, reply| {
            if round < ROUNDS {
                network::frame(round, member, reply)
            } else {
                network::shard_frame(round, shard, member, reply)
            }
        };
        let packets: [_; BATCH] = core::array::from_fn(|member| frame(member, false));
        let frames = packets
            .each_ref()
            .map(<[u8; network::FRAME_BYTES]>::as_slice);
        signal.deadline = uptime().saturating_add(IO_TIMEOUT_NS);
        pair.exchange(pages, &frames, signal, |member, got| {
            got == frame(member, true)
        })
        .map_err(exchange_failure)?;
    }
    Ok(uptime())
}

fn exchange_failure(reason: ExchangeError<Failure>) -> Failure {
    match reason {
        ExchangeError::Ring => Failure::Child,
        ExchangeError::Signal(reason) => reason,
    }
}

fn await_workers(session: &mut Session, ready: impl Fn() -> bool) -> Result<(), Failure> {
    let deadline = uptime().saturating_add(CONTROL_TIMEOUT_NS);
    while !ready() {
        if uptime() >= deadline {
            return Err(Failure::Child);
        }
        session.submit(Submission::simple(Opcode::Timer, 0, POLL_NS))?;
    }
    Ok(())
}

struct Signal {
    generation: u64,
    shard: usize,
    deadline: u64,
}

impl Signal {
    fn queue(&self, direction: Direction) -> u64 {
        (2 * self.shard + direction as usize) as u64
    }
}

impl CompletionSignal for Signal {
    type Error = Failure;

    fn notify(&mut self, direction: Direction) -> Result<u64, Failure> {
        call(
            Call::NetworkNotify,
            [self.generation, self.queue(direction), 0, 0, 0],
        )
    }

    fn wait(&mut self, direction: Direction, sequence: u64) -> Result<u64, Failure> {
        call(
            Call::NetworkWait,
            [
                self.generation,
                self.queue(direction),
                sequence,
                self.deadline,
                0,
            ],
        )
    }
}

fn uptime() -> u64 {
    witness_rt::call(Call::Uptime, 0)
}

fn call(call: Call, arguments: [u64; 5]) -> Result<u64, Failure> {
    let answer = witness_rt::call_with(call, arguments).cast_signed();
    if answer >= 0 {
        Ok(answer as u64)
    } else {
        Err(Failure::Refused(
            Opcode::VirtioNetworkQueue,
            answer.unsigned_abs() as u32,
        ))
    }
}

struct Pages(usize);

impl Pages {
    fn page(&self, index: usize) -> Data {
        Data::mapped(MAPPED + ((self.0 * PAGES + index) * PAGE_BYTES) as u64)
    }
}

impl Memory for Pages {
    fn write(&mut self, page: usize, offset: usize, bytes: &[u8]) -> bool {
        self.page(page).write(offset, bytes);
        true
    }

    fn write_index(&mut self, page: usize, offset: usize, value: u16) -> bool {
        self.page(page).write_u16(offset, value);
        true
    }

    fn read_index(&self, page: usize) -> Option<u16> {
        Some(self.page(page).read_u16(split::RING_INDEX))
    }

    fn read(&self, page: usize, offset: usize, bytes: &mut [u8]) -> bool {
        self.page(page).read(offset, bytes);
        true
    }
}
