use alloc::vec::Vec;
use core::sync::atomic::{AtomicU8, AtomicUsize, Ordering};

use native_abi::witness::block_bench::{LANES, ROUNDS, WARMUP_ROUNDS};
use virtio::block::SECTOR_BYTES;
use virtio::block::queue::{Operation, PAGES, PAIRS, Queue, REQUESTS, verify_data};
use virtio::split::{self, Memory};
use world_tree::NodeRef;
use wost::arch::current::percpu;
use wost::mm::{DmaSegment, DmaView, allocate_contiguous};
use wost::sync::{Leaf, SpinLock};

use super::{BLOCK, Device, Profile, Shard, quarantine};
use crate::thread::{self, ThreadContext};
use crate::wait::WaitQueue;
use crate::{info, time, warn, world};

const IO_TIMEOUT_NS: u64 = 1_000_000_000;
const WAITING: u8 = 0;
const RUN: u8 = 1;
const ABORT: u8 = 2;

static LANES_STATE: [Lane; LANES] = [const {
    Lane {
        work: SpinLock::new(None),
    }
}; LANES];
static START: AtomicU8 = AtomicU8::new(WAITING);
static START_WAIT: WaitQueue = WaitQueue::new();
static CONTROL: WaitQueue = WaitQueue::new();
static READY: AtomicUsize = AtomicUsize::new(0);
static FINISHED: AtomicUsize = AtomicUsize::new(0);

struct Lane {
    work: SpinLock<Leaf, Option<Work>>,
}

struct Work {
    pages: [DmaSegment; PAGES],
    queue: Queue,
    cpu: usize,
    sample: Result<Sample, &'static str>,
}

struct Sample {
    finished: u64,
    processors: u64,
}

pub(crate) fn run(context: &mut ThreadContext) {
    info!("block-bench: image marker v1");
    match measure(context) {
        Ok(elapsed_ns) => {
            let requests = LANES * REQUESTS * ROUNDS;
            info!(
                "block-bench: kernel queues={LANES} batch={REQUESTS} requests={requests} elapsed_ns={elapsed_ns}"
            );
        }
        Err(reason) => warn!("block-bench: failed {reason}"),
    }
}

fn measure(context: &mut ThreadContext) -> Result<u64, &'static str> {
    let root = world::root().ok_or("no root world")?;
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
    let mut addresses = [[[0; 2]; PAIRS]; LANES];
    for (pages, addresses) in segments.chunks_exact(PAGES).zip(&mut addresses) {
        for (page, target) in pages.iter().zip(addresses.as_flattened_mut()) {
            *target = page.address().ok_or("DMA address missing")?.get();
        }
    }
    let mut device = {
        let mut driver = BLOCK.state.lock();
        if driver.active.is_some()
            || driver
                .device
                .as_ref()
                .is_none_or(|device| device.profile != (Profile::Block { writable: false }))
        {
            return Err("read-only device unavailable");
        }
        driver.device.take().ok_or("read-only device unavailable")?
    };
    let result = execute(context, root, &mut device, &mut segments, addresses);
    let stopped = device.stop(&mut [&mut segments], None);
    let mut driver = BLOCK.state.lock();
    driver.device = Some(device);
    if !stopped {
        quarantine(&mut driver);
        return Err("device retirement failed");
    }
    result
}

fn execute(
    context: &mut ThreadContext,
    root: NodeRef,
    device: &mut Device,
    segments: &mut Vec<DmaSegment>,
    addresses: [[[u64; 2]; PAIRS]; LANES],
) -> Result<u64, &'static str> {
    let shards = device
        .start(&mut [segments], None)
        .map_err(|_| "queue startup failed")?;
    let shards: [Shard; LANES] = shards
        .as_slice()
        .try_into()
        .map_err(|_| "four queues are required")?;
    let (doorbells, _, _) = device
        .lend_doorbells(&BLOCK.doorbells, root, 0, &shards)
        .map_err(|_| "doorbell loan failed")?;
    {
        let mut pages = segments.drain(..);
        for ((lane, shard), addresses) in LANES_STATE.iter().zip(&shards).zip(addresses) {
            *lane.work.lock_leaf() = Some(Work {
                pages: core::array::from_fn(|_| {
                    pages
                        .next()
                        .unwrap_or_else(|| panic!("a benchmark lane lost a DMA page"))
                }),
                queue: Queue::new(addresses),
                cpu: shard.cpu,
                sample: Err("worker did not start"),
            });
        }
    }
    let started = (0..LANES)
        .take_while(|&index| thread::spawn(context, "virtio-block-bench", worker, index).is_ok())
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
    let mut result = Ok(Sample {
        finished: start,
        processors: 0,
    });
    for lane in &LANES_STATE {
        let work = lane
            .work
            .lock_leaf()
            .take()
            .unwrap_or_else(|| panic!("a benchmark worker did not return its DMA pages"));
        segments.extend(work.pages);
        result = result.and_then(|total| {
            work.sample.map(|sample| Sample {
                finished: total.finished.max(sample.finished),
                processors: total.processors | sample.processors,
            })
        });
    }
    device.return_notify_bar(doorbells.reclaim());
    let sample = result?;
    if sample.processors.count_ones() as usize != LANES || !time::is_calibrated() {
        return Err("workers did not measure on four processors");
    }
    sample
        .finished
        .checked_sub(start)
        .filter(|time| *time != 0)
        .ok_or("invalid elapsed time")
}

fn worker(context: &mut ThreadContext, index: usize) {
    let lane = &LANES_STATE[index];
    let mut work = lane
        .work
        .lock_leaf()
        .take()
        .unwrap_or_else(|| panic!("a benchmark worker started without DMA pages"));
    let warmed = read_batches(context, index, &mut work, WARMUP_ROUNDS);
    READY.fetch_add(1, Ordering::Release);
    CONTROL.wake_one();
    while START.load(Ordering::Acquire) == WAITING {
        START_WAIT.wait_unless(context, || START.load(Ordering::Acquire) != WAITING);
    }
    if START.load(Ordering::Acquire) == RUN {
        work.sample = warmed.and_then(|_| read_batches(context, index, &mut work, ROUNDS));
    }
    *lane.work.lock_leaf() = Some(work);
    FINISHED.fetch_add(1, Ordering::Release);
    CONTROL.wake_one();
}

fn read_batches(
    context: &mut ThreadContext,
    index: usize,
    work: &mut Work,
    rounds: usize,
) -> Result<Sample, &'static str> {
    let operations: [Operation<'_>; REQUESTS] =
        core::array::from_fn(|member| Operation::Read((index * REQUESTS + member) as u64));
    let mut views = Vec::new();
    views
        .try_reserve_exact(PAGES)
        .map_err(|_| "DMA view allocation failed")?;
    for page in &mut work.pages {
        views.push(page.access().ok_or("DMA page unavailable")?);
    }
    let mut memory = Pages(views.try_into().map_err(|_| "DMA page count changed")?);
    let mut processors = 0;
    for _ in 0..rounds {
        processors |= 1 << percpu::processor();
        let batch = work
            .queue
            .submit(&mut memory, &operations, true)
            .ok_or("submit failed")?;
        let mut sequence = BLOCK
            .doorbells
            .access(index, |_, doorbell| {
                let sequence = BLOCK.interrupt_sequence(work.cpu);
                doorbell.ring();
                sequence
            })
            .ok_or("doorbell unavailable")?;
        let deadline = time::now_ns().saturating_add(IO_TIMEOUT_NS);
        while !work
            .queue
            .poll(&memory, batch)
            .ok_or("invalid completion")?
        {
            if !time::is_calibrated() || time::now_ns() >= deadline {
                return Err("completion timed out");
            }
            BLOCK.interrupts[work.cpu]
                .waiters
                .wait_until(context, Some(deadline), || {
                    BLOCK.interrupt_sequence(work.cpu) != sequence
                });
            sequence = BLOCK.interrupt_sequence(work.cpu);
        }
        for member in 0..REQUESTS {
            let slot = batch.read_slot(member).ok_or("missing read slot")?;
            if !verify_data(&memory, slot, &[0; SECTOR_BYTES as usize]) {
                return Err("invalid read payload");
            }
        }
    }
    Ok(Sample {
        finished: time::now_ns(),
        processors,
    })
}

struct Pages<'segment>([DmaView<'segment>; PAGES]);

impl Memory for Pages<'_> {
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
