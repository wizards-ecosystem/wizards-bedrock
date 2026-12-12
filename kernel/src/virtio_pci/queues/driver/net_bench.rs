use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use native_abi::witness::network::{self, BATCH, LANES, SAMPLES, WARMUP};
use virtio::net::{CompletionSignal, Direction, ExchangeError, PAGES, PAIRS, Pair};
use virtio::split::{self, Memory};
use wost::arch::current::percpu;
use wost::mm::{DmaSegment, DmaView, allocate_contiguous};
use wost::sync::{Leaf, SpinLock};

use super::{Device, NETWORK, Shard, quarantine};
use crate::thread::{self, ThreadContext};
use crate::wait::WaitQueue;
use crate::{info, time, warn, world};

const IO_TIMEOUT_NS: u64 = 5_000_000_000;
const WAITING: u8 = 0;
const RUN: u8 = 1;
const ABORT: u8 = 2;

static WORKERS: [SpinLock<Leaf, Option<Work>>; LANES] = [const { SpinLock::new(None) }; LANES];
static START: AtomicU8 = AtomicU8::new(WAITING);
static START_WAIT: WaitQueue = WaitQueue::new();
static CONTROL: WaitQueue = WaitQueue::new();
static READY: AtomicUsize = AtomicUsize::new(0);
static FINISHED: AtomicUsize = AtomicUsize::new(0);

struct Work {
    pages: Vec<DmaSegment>,
    pair: Pair,
    cpu: usize,
    sample: Result<u64, &'static str>,
}

pub(crate) fn run(context: &mut ThreadContext) {
    info!("net-bench: image marker v1");
    match measure(context) {
        Ok((elapsed, processors)) => {
            let frames = LANES * BATCH * SAMPLES;
            info!(
                "net-bench: kernel pairs={LANES} batch={BATCH} frames={frames} elapsed_ns={elapsed} processors={processors:#x}"
            );
        }
        Err(reason) => warn!("net-bench: failed {reason}"),
    }
}

fn measure(context: &mut ThreadContext) -> Result<(u64, u64), &'static str> {
    if !time::is_calibrated() || percpu::online_count() != LANES {
        return Err("four processors and a calibrated clock are required");
    }
    let mut segments = Vec::new();
    segments
        .try_reserve_exact(LANES * PAGES)
        .map_err(|_| "DMA allocation failed")?;
    for _ in 0..LANES * PAGES {
        let page = allocate_contiguous(1, 1)
            .and_then(DmaSegment::zeroed)
            .ok_or("DMA allocation failed")?;
        segments.push(page);
    }
    let allocate_control = || {
        allocate_contiguous(1, 1)
            .and_then(DmaSegment::zeroed)
            .ok_or("control queue allocation failed")
    };
    let mut control = [allocate_control()?, allocate_control()?];
    let mut device = {
        let mut driver = NETWORK.state.lock();
        if driver.active.is_some() {
            return Err("network device is active");
        }
        driver.device.take().ok_or("network device unavailable")?
    };
    let result = execute(context, &mut device, &mut segments, &mut control);
    let stopped = device.stop(&mut [&mut segments], Some(&mut control));
    let mut driver = NETWORK.state.lock();
    driver.device = Some(device);
    if !stopped {
        quarantine(&mut driver);
        return Err("device retirement failed");
    }
    result
}

fn execute(
    context: &mut ThreadContext,
    device: &mut Device,
    segments: &mut Vec<DmaSegment>,
    control: &mut [DmaSegment; 2],
) -> Result<(u64, u64), &'static str> {
    let root = world::root().ok_or("no root world")?;
    let shards = device
        .start(&mut [segments], Some(control))
        .map_err(|_| "queue startup failed")?;
    let shards: [Shard; LANES] = shards
        .as_slice()
        .try_into()
        .map_err(|_| "four queue pairs are required")?;
    let mut lanes: [Vec<DmaSegment>; LANES] = core::array::from_fn(|_| Vec::new());
    for lane in &mut lanes {
        lane.try_reserve_exact(PAGES)
            .map_err(|_| "DMA allocation failed")?;
    }
    let mut addresses = [[[0; 2]; PAIRS]; LANES];
    for (pages, addresses) in segments.chunks_exact(PAGES).zip(&mut addresses) {
        for (page, target) in pages.iter().zip(addresses.as_flattened_mut()) {
            *target = page.address().ok_or("DMA address missing")?.get();
        }
    }
    let (doorbells, _, _) = device
        .lend_doorbells(&NETWORK.doorbells, root, 0, &shards)
        .map_err(|_| "doorbell loan failed")?;
    {
        let mut pages = segments.drain(..LANES * PAGES);
        for (((worker, shard), addresses), mut lane) in
            WORKERS.iter().zip(&shards).zip(addresses).zip(lanes)
        {
            lane.extend(pages.by_ref().take(PAGES));
            *worker.lock_leaf() = Some(Work {
                pages: lane,
                pair: Pair::new(addresses),
                cpu: shard.cpu,
                sample: Err("worker did not start"),
            });
        }
    }
    let started = shards
        .iter()
        .enumerate()
        .take_while(|&(index, shard)| {
            thread::spawn_on(context, "virtio-net-bench", worker, index, shard.cpu).is_ok()
        })
        .count();
    while READY.load(Ordering::Acquire) != started {
        CONTROL.wait_unless(context, || READY.load(Ordering::Acquire) == started);
    }
    let start = time::now_ns();
    START.store(
        if started == LANES { RUN } else { ABORT },
        Ordering::Release,
    );
    START_WAIT.wake_all();
    while FINISHED.load(Ordering::Acquire) != started {
        CONTROL.wait_unless(context, || FINISHED.load(Ordering::Acquire) == started);
    }
    let mut result = Ok((start, 0));
    for worker in &WORKERS {
        let work = worker
            .lock_leaf()
            .take()
            .unwrap_or_else(|| panic!("a benchmark worker did not return its DMA pages"));
        segments.extend(work.pages);
        result = result.and_then(|(end, processors)| {
            work.sample
                .map(|time| (end.max(time), processors | (1u64 << work.cpu)))
        });
    }
    device.return_notify_bar(doorbells.reclaim());
    let (finished, processors) = result?;
    let elapsed = finished
        .checked_sub(start)
        .filter(|elapsed| *elapsed > 0)
        .ok_or("invalid duration")?;
    Ok((elapsed, processors))
}

fn worker(context: &mut ThreadContext, index: usize) {
    let worker = &WORKERS[index];
    let mut work = worker
        .lock_leaf()
        .take()
        .unwrap_or_else(|| panic!("a benchmark worker started without DMA pages"));
    let warmed = batches(context, index, &mut work, 0..WARMUP);
    READY.fetch_add(1, Ordering::Release);
    CONTROL.wake_one();
    while START.load(Ordering::Acquire) == WAITING {
        START_WAIT.wait_unless(context, || START.load(Ordering::Acquire) != WAITING);
    }
    if START.load(Ordering::Acquire) == RUN {
        work.sample =
            warmed.and_then(|_| batches(context, index, &mut work, WARMUP..WARMUP + SAMPLES));
    }
    *worker.lock_leaf() = Some(work);
    FINISHED.fetch_add(1, Ordering::Release);
    CONTROL.wake_one();
}

fn batches(
    context: &mut ThreadContext,
    shard: usize,
    work: &mut Work,
    rounds: core::ops::Range<usize>,
) -> Result<u64, &'static str> {
    let mut views = Vec::new();
    views
        .try_reserve_exact(PAGES)
        .map_err(|_| "DMA view allocation failed")?;
    for page in &mut work.pages {
        views.push(page.access().ok_or("DMA page unavailable")?);
    }
    let mut memory = Pages(&mut views);
    let mut signal = Signal {
        context,
        shard,
        cpu: work.cpu,
        deadline: 0,
    };
    for round in rounds {
        if percpu::processor() != work.cpu {
            return Err("worker migrated away from its queue pair");
        }
        let packets: [_; BATCH] =
            core::array::from_fn(|member| network::shard_frame(round, shard, member, false));
        let frames = packets
            .each_ref()
            .map(<[u8; network::FRAME_BYTES]>::as_slice);
        signal.deadline = time::now_ns().saturating_add(IO_TIMEOUT_NS);
        let mut replies = network::Replies::new(round, shard);
        work.pair
            .exchange(&mut memory, &frames, &mut signal, |_, frame| {
                replies.accept(frame)
            })
            .map_err(|reason| match reason {
                ExchangeError::Ring(error) => {
                    warn!("net-bench: lane {shard} round {round} ring error: {error:?}");
                    "invalid ring"
                }
                ExchangeError::Payload { member } => {
                    warn!("net-bench: lane {shard} round {round} frame {member} did not match");
                    "invalid payload"
                }
                ExchangeError::Signal(reason) => reason,
            })?;
    }
    Ok(time::now_ns())
}

struct Signal<'context> {
    context: &'context mut ThreadContext,
    shard: usize,
    cpu: usize,
    deadline: u64,
}

impl CompletionSignal for Signal<'_> {
    type Error = &'static str;

    fn notify(&mut self, direction: Direction) -> Result<u64, Self::Error> {
        NETWORK
            .doorbells
            .access(2 * self.shard + direction as usize, |_, doorbell| {
                let before = NETWORK.interrupt_sequence(self.cpu);
                doorbell.ring();
                before
            })
            .ok_or("doorbell unavailable")
    }

    fn wait(&mut self, _: Direction, after: u64) -> Result<u64, Self::Error> {
        let sequence = || NETWORK.interrupt_sequence(self.cpu);
        while sequence() == after {
            if !time::is_calibrated() || time::now_ns() >= self.deadline {
                return Err("completion timed out");
            }
            NETWORK.interrupts[self.cpu].waiters.wait_until(
                self.context,
                Some(self.deadline),
                || sequence() != after,
            );
        }
        Ok(sequence())
    }
}

struct Pages<'views, 'segment>(&'views mut [DmaView<'segment>]);

impl Memory for Pages<'_, '_> {
    fn write(&mut self, page: usize, offset: usize, bytes: &[u8]) -> bool {
        self.0
            .get_mut(page)
            .is_some_and(|page| page.write_at(offset, bytes))
    }

    fn write_index(&mut self, page: usize, offset: usize, value: u16) -> bool {
        self.0
            .get_mut(page)
            .is_some_and(|page| page.write_u16(offset, value))
    }

    fn read_index(&self, page: usize) -> Option<u16> {
        self.0.get(page)?.read_u16(split::RING_INDEX)
    }

    fn read(&self, page: usize, offset: usize, bytes: &mut [u8]) -> bool {
        self.0
            .get(page)
            .is_some_and(|page| page.read_at(offset, bytes))
    }
}
