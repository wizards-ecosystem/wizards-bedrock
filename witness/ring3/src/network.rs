use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::NETWORK;
use native_abi::witness::network::{self, BATCH, LANES, ROUNDS};
use native_abi::{Call, PAGE_BYTES, Rights, wait, witness};
use virtio::net::{CompletionSignal, Direction, ExchangeError, PAGES, PAIRS, Pair};
use witness_rt::{Data, Entry, Ring};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::packet::read_packet;
use crate::queue_pages::{Loan, QueuePages, open_pair, send_pair};
use crate::supervisor::with_world_threads;
use crate::worlds::CHILD_FRAMES;

const MAPPED: u64 = 0x4000_0000;
const STACK_BASE: u64 = 0x4010_0000;
const IO_TIMEOUT_NS: u64 = 5_000_000_000;
const CONTROL_TIMEOUT_NS: u64 = 30_000_000_000;
const FAILED: u64 = u64::MAX;

static WORKERS: [Worker; LANES] = [const {
    Worker {
        queue: AtomicU64::new(0),
        addresses: [const { AtomicU64::new(0) }; PAIRS * 2],
        finished: AtomicU64::new(0),
    }
}; LANES];
static RING: AtomicU64 = AtomicU64::new(0);
static FIRST: AtomicUsize = AtomicUsize::new(0);
static READY: AtomicUsize = AtomicUsize::new(0);
static START: AtomicBool = AtomicBool::new(false);

struct Worker {
    queue: AtomicU64,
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
            CHILD_FRAMES,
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
                handoff::offer(program, channel, first as u64, [(memory, rights)])?;
                let loan = Loan {
                    world,
                    card: flags::NETWORK_SHARD,
                    generation,
                };
                for shard in 0..lanes {
                    let queue = open_once(program, loan, previous, shard as u32)?;
                    send_pair(program, channel, queue)?;
                }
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

// A pair opens once in a generation, and only in the live one.
pub(super) fn open_once(
    program: &mut BootProgram,
    loan: Loan,
    previous: u64,
    shard: u32,
) -> Result<u64, Failure> {
    let queue = open_pair(program, loan, shard)?;
    let retired = Loan {
        generation: previous,
        ..loan
    };
    for (loan, expected) in [(loan, status::BUSY), (retired, status::DEAD)] {
        match open_pair(program, loan, shard) {
            Err(Failure::Refused(Opcode::NetworkQueueOpen, code)) if code == expected => {}
            _ => return Err(Failure::Child),
        }
    }
    Ok(queue)
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (first, [memory]) = handoff::read(&mut session, &mut data, channel)?;
    if !(first < ROUNDS as u64
        || first == network::FENCED_START as u64
        || first == network::RECONNECT as u64)
    {
        return Err(Failure::Child);
    }
    let first = first as usize;
    let lanes = if first < ROUNDS { 1 } else { LANES };
    session.map(0, memory, MAPPED, (PAGES * lanes) as u32, flags::MAP_WRITE)?;

    for lane in WORKERS.iter().take(lanes) {
        let ([], [queue]) = read_packet(&mut session, &mut data, channel)?;
        let requests: [Submission; PAIRS] = core::array::from_fn(|pair| {
            Submission::about(Opcode::VirtioNetworkQueue, 0, queue, 0).offset(pair as u64)
        });
        for (slots, answer) in lane
            .addresses
            .chunks_exact(2)
            .zip(session.submit_batch(requests)?)
        {
            slots[0].store(answer.value, Ordering::Relaxed);
            slots[1].store(answer.extra, Ordering::Relaxed);
        }
        lane.queue.store(queue, Ordering::Relaxed);
    }
    FIRST.store(first, Ordering::Release);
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
    for (shard, lane) in WORKERS.iter().take(lanes).enumerate() {
        session.submit(Submission {
            handle: lane.queue.load(Ordering::Relaxed),
            offset: STACK_BASE + (shard + 1) as u64 * u64::from(STACK_PAGES) * PAGE_BYTES as u64,
            second: network::WORKER + shard as u64,
            flags: flags::NETWORK_SHARD,
            ..Submission::simple(Opcode::ThreadCreate, 0, crate::thread_entry())
        })?;
    }
    crate::event::until(CONTROL_TIMEOUT_NS, || {
        READY.load(Ordering::Acquire) == lanes
    })?;
    // The second connection's worker takes the ring over, and waits on it.
    if first == 1 {
        RING.store(entry.ring(), Ordering::Relaxed);
    }
    let start = uptime();
    START.store(true, Ordering::Release);
    crate::event::signal();
    crate::event::until(CONTROL_TIMEOUT_NS, || {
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
    let first = FIRST.load(Ordering::Acquire);
    let addresses = core::array::from_fn(|pair| {
        [
            lane.addresses[2 * pair].load(Ordering::Relaxed),
            lane.addresses[2 * pair + 1].load(Ordering::Relaxed),
        ]
    });
    let mut pair = Pair::new(addresses);
    let mut pages = QueuePages(MAPPED + (shard * PAGES * PAGE_BYTES) as u64);
    let mut signal = Signal {
        queue: lane.queue.load(Ordering::Relaxed),
        shard,
        deadline: 0,
        ring: None,
    };
    let (warmup, samples) = if first == network::FENCED_START {
        (network::WARMUP, network::SAMPLES)
    } else {
        (0, 1)
    };
    let warmed = batches(&mut pair, &mut pages, &mut signal, first..first + warmup);
    READY.fetch_add(1, Ordering::Release);
    crate::event::signal();
    let result = warmed.and_then(|_| {
        crate::event::until(CONTROL_TIMEOUT_NS, || START.load(Ordering::Acquire))?;
        let ring = RING.load(Ordering::Relaxed);
        signal.ring = (ring != 0).then(|| Session::over(Ring::mapped(ring)));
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
    crate::event::signal();
    match result {
        Ok(_) => witness::AGREED,
        Err(failure) => failure.exit_status(),
    }
}

fn batches(
    pair: &mut Pair,
    pages: &mut QueuePages,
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
        let mut replies = network::Replies::new(round, shard);
        pair.exchange(pages, &frames, signal, |member, got| {
            if round < ROUNDS {
                got == frame(member, true)
            } else {
                replies.accept(got)
            }
        })
        .map_err(exchange_failure)?;
    }
    Ok(uptime())
}

fn exchange_failure(reason: ExchangeError<Failure>) -> Failure {
    match reason {
        ExchangeError::Ring(_) | ExchangeError::Payload { .. } => Failure::Child,
        ExchangeError::Signal(reason) => reason,
    }
}

struct Signal {
    queue: u64,
    shard: usize,
    deadline: u64,
    ring: Option<Session>,
}

impl CompletionSignal for Signal {
    type Error = Failure;

    fn notify(&mut self, direction: Direction) -> Result<u64, Failure> {
        call(Call::NetworkNotify, [self.queue, direction as u64, 0, 0, 0])
    }

    fn wait(&mut self, _: Direction, sequence: u64) -> Result<u64, Failure> {
        if let Some(session) = &mut self.ring {
            return next_interrupt(session, self.queue, sequence);
        }
        call(
            Call::NetworkWait,
            [self.queue, sequence, self.deadline, 0, 0],
        )
    }
}

pub(super) fn next_interrupt(
    session: &mut Session,
    queue: u64,
    after: u64,
) -> Result<u64, Failure> {
    Ok(session
        .submit(Submission {
            second: after,
            ..Submission::about(Opcode::NetworkInterrupt, 0, queue, 0)
        })?
        .value)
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
