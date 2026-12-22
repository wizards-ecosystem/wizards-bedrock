use core::sync::atomic::{AtomicU64, Ordering};

use e1000e::{BUFFER_PAGES, CompletionSignal, ExchangeError, PAGES, Pair};
use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::E1000E;
use native_abi::witness::e1000e::{
    BATCHES_PER_CPU, FENCED_START, GENERATIONS, WARMUP, WORKER, decode_sample, encode_sample, frame,
};
use native_abi::witness::network::{self, BATCH};
use native_abi::{Call, PAGE_BYTES, Rights, wait};
use witness_rt::{Data, Entry, Ring};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::network::{next_interrupt, open_once};
use crate::packet::read_packet;
use crate::queue_pages::{Loan, QueuePages, send_pair};
use crate::supervisor::with_world_threads;
use crate::worlds::CHILD_FRAMES;

const MAPPED: u64 = 0x4000_0000;
const STACK_BASE: u64 = 0x4010_0000;
const IO_TIMEOUT_NS: u64 = 5_000_000_000;
const CONTROL_TIMEOUT_NS: u64 = 30_000_000_000;

static TX_PAGES: [AtomicU64; BUFFER_PAGES] = [const { AtomicU64::new(0) }; BUFFER_PAGES];
static RX_PAGES: [AtomicU64; BUFFER_PAGES] = [const { AtomicU64::new(0) }; BUFFER_PAGES];
static QUEUE: AtomicU64 = AtomicU64::new(0);
static RING: AtomicU64 = AtomicU64::new(0);
static FINISHED: AtomicU64 = AtomicU64::new(0);

pub(super) fn exercise(program: &mut BootProgram) -> Result<u64, Failure> {
    let memory = program
        .session
        .submit(Submission {
            second: 1,
            flags: flags::E1000E_QUEUE,
            ..Submission::simple(Opcode::MemoryCreate, 0, PAGES as u64)
        })?
        .value;
    let mut previous = 0;
    let mut supervisor_sample = 0;
    for cpu in 0..GENERATIONS {
        let (generation, process, channel) =
            with_world_threads(program, CHILD_FRAMES, 2, |program, world| {
                let generation = program
                    .session
                    .submit(Submission {
                        second: memory,
                        length: cpu as u32,
                        ..Submission::about(Opcode::E1000eAttach, 0, world, 0)
                    })?
                    .value;
                if generation <= previous {
                    return Err(Failure::Child);
                }
                let (process, channel) = program.spawn_connected(Child {
                    world,
                    argument: E1000E,
                    stack_pages: STACK_PAGES,
                    grants: None,
                })?;
                let rights = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
                handoff::offer(program, channel, cpu as u64, [(memory, rights)])?;
                let loan = Loan {
                    world,
                    card: flags::E1000E_SHARD,
                    generation,
                };
                let queue = open_once(program, loan, previous, 0)?;
                send_pair(program, channel, queue)?;
                let (sample, []) = handoff::read(&mut program.session, &mut program.data, channel)?;
                if !decode_sample(sample).is_some_and(|(measured, _)| measured == cpu) {
                    return Err(Failure::Child);
                }
                if cpu == 0 {
                    supervisor_sample = sample;
                } else if program.wait(process)? != (wait::EXITED, sample) {
                    return Err(Failure::Child);
                }
                Ok((generation, process, channel))
            })?;
        if cpu == 0 && program.wait(process)?.0 != wait::KILLED {
            return Err(Failure::Child);
        }
        program.handle(Opcode::Close, channel)?;
        previous = generation;
    }
    program.handle(Opcode::Close, memory)?;
    Ok(supervisor_sample)
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (cpu, [memory]) = handoff::read(&mut session, &mut data, channel)?;
    let ([], [queue]) = read_packet(&mut session, &mut data, channel)?;
    if cpu >= GENERATIONS as u64 {
        return Err(Failure::Child);
    }
    session.map(0, memory, MAPPED, PAGES as u32, flags::MAP_WRITE)?;
    for pair in (0..BUFFER_PAGES).step_by(8) {
        let requests: [Submission; 8] = core::array::from_fn(|index| {
            Submission::about(Opcode::E1000eQueue, 0, queue, 0).offset((pair + index) as u64)
        });
        for (index, answer) in session.submit_batch(requests)?.into_iter().enumerate() {
            TX_PAGES[pair + index].store(answer.value, Ordering::Relaxed);
            RX_PAGES[pair + index].store(answer.extra, Ordering::Relaxed);
        }
    }
    QUEUE.store(queue, Ordering::Release);
    let stack = session
        .submit(Submission::simple(
            Opcode::MemoryCreate,
            0,
            u64::from(STACK_PAGES),
        ))?
        .value;
    session.map(0, stack, STACK_BASE, STACK_PAGES, flags::MAP_WRITE)?;
    session.submit(Submission {
        handle: queue,
        offset: STACK_BASE + u64::from(STACK_PAGES) * PAGE_BYTES as u64,
        second: WORKER + cpu,
        flags: flags::E1000E_SHARD,
        ..Submission::simple(Opcode::ThreadCreate, 0, crate::thread_entry())
    })?;
    // The worker has the ring until it finishes.
    RING.store(entry.ring(), Ordering::Release);
    crate::event::signal();
    crate::event::until(CONTROL_TIMEOUT_NS, || FINISHED.load(Ordering::Acquire) != 0)?;
    let mut session = Session::over(Ring::mapped(entry.ring()));
    let sample = FINISHED.load(Ordering::Acquire);
    if decode_sample(sample).is_none() {
        return Err(Failure::Child);
    }
    handoff::send(&mut session, &mut data, channel, sample, &[])?;
    if cpu == 0 {
        handoff::read::<0>(&mut session, &mut data, channel)?;
        return Err(Failure::Child);
    }
    Ok(sample)
}

pub(super) fn thread(cpu: usize) -> u64 {
    let result = measure(cpu);
    FINISHED.store(
        result.as_ref().copied().unwrap_or(u64::MAX),
        Ordering::Release,
    );
    crate::event::signal();
    result.map_or_else(Failure::exit_status, |_| 0)
}

fn measure(cpu: usize) -> Result<u64, Failure> {
    let queue = QUEUE.load(Ordering::Acquire);
    if raw_notify(queue, u64::MAX, e1000e::DESCRIPTORS as u64) != -i64::from(status::DENIED) {
        return Err(Failure::Child);
    }
    let tx = core::array::from_fn(|index| TX_PAGES[index].load(Ordering::Relaxed));
    let rx = core::array::from_fn(|index| RX_PAGES[index].load(Ordering::Relaxed));
    let mut pair = Pair::new(tx, rx).map_err(|_| Failure::Child)?;
    let mut pages = QueuePages(MAPPED);
    crate::event::until(CONTROL_TIMEOUT_NS, || RING.load(Ordering::Acquire) != 0)?;
    let ring = Ring::mapped(RING.load(Ordering::Relaxed));
    let mut signal = Signal {
        queue,
        ring: Some(Session::over(ring)),
    };
    let first = FENCED_START + cpu * BATCHES_PER_CPU;
    let mut exchange = |batch, signal: &mut Signal| {
        let frames: [_; BATCH] = core::array::from_fn(|index| frame(batch, index, false));
        let frames = frames
            .each_ref()
            .map(<[u8; network::FRAME_BYTES]>::as_slice);
        pair.exchange(&mut pages, &frames, signal, |index, received| {
            received == frame(batch, index, true)
        })
        .map_err(|error| match error {
            ExchangeError::Ring(_) => Failure::Child,
            ExchangeError::Signal(error) => error,
        })
    };
    // The first batch waits on the ring, the rest in the kernel's combined exchange.
    exchange(first, &mut signal)?;
    signal.ring = None;
    for batch in first + 1..first + WARMUP {
        exchange(batch, &mut signal)?;
    }
    let start = uptime();
    for batch in first + WARMUP..first + BATCHES_PER_CPU {
        exchange(batch, &mut signal)?;
    }
    let sample = encode_sample(cpu, uptime().saturating_sub(start)).ok_or(Failure::Child)?;
    if cpu == 0 {
        let tail = pair
            .post_receive(&mut pages, 1)
            .map_err(|_| Failure::Child)?;
        answer(raw_notify(queue, u64::from(tail), u64::MAX))?;
    }
    Ok(sample)
}

fn uptime() -> u64 {
    witness_rt::call(Call::Uptime, 0)
}

struct Signal {
    queue: u64,
    ring: Option<Session>,
}

impl CompletionSignal for Signal {
    type Error = Failure;

    fn publish(&mut self, receive: u32, transmit: u32) -> Result<u64, Failure> {
        if self.ring.is_some() {
            return answer(raw_notify(self.queue, receive.into(), transmit.into()));
        }
        answer(
            witness_rt::call_with(
                Call::E1000eExchange,
                [
                    self.queue,
                    receive.into(),
                    transmit.into(),
                    IO_TIMEOUT_NS,
                    0,
                ],
            )
            .cast_signed(),
        )
    }

    fn wait(&mut self, sequence: u64) -> Result<u64, Failure> {
        if let Some(session) = &mut self.ring {
            return next_interrupt(session, self.queue, sequence);
        }
        answer(
            witness_rt::call_with(
                Call::E1000eWait,
                [
                    self.queue,
                    sequence,
                    uptime().saturating_add(IO_TIMEOUT_NS),
                    0,
                    0,
                ],
            )
            .cast_signed(),
        )
    }
}

fn raw_notify(queue: u64, receive: u64, transmit: u64) -> i64 {
    witness_rt::call_with(Call::E1000eNotify, [queue, receive, transmit, 0, 0]).cast_signed()
}

fn answer(result: i64) -> Result<u64, Failure> {
    if result >= 0 {
        Ok(result as u64)
    } else {
        Err(Failure::Refused(
            Opcode::E1000eQueue,
            result.unsigned_abs() as u32,
        ))
    }
}
