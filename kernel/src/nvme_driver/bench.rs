use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use native_abi::witness::nvme::{self, BATCH, LANES, ROUNDS, WARMUP_ROUNDS};
use wost::arch::current::percpu;
use wost::mm::{DmaSegment, allocate_contiguous};
use wost::sync::{Leaf, SpinLock};

use crate::nvme::{Lane, open_lane};
use crate::thread::{self, ThreadContext};
use crate::wait::WaitQueue;
use crate::{info, time, warn};

const WAITING: u8 = 0;
const RUN: u8 = 1;
const ABORT: u8 = 2;

static START: AtomicU8 = AtomicU8::new(WAITING);
static RETIRE: AtomicBool = AtomicBool::new(false);
static READY: AtomicUsize = AtomicUsize::new(0);
static STOPPED: AtomicUsize = AtomicUsize::new(0);
static FINISHED: AtomicUsize = AtomicUsize::new(0);
static CONTROL: WaitQueue = WaitQueue::new();
static GATE: WaitQueue = WaitQueue::new();
static SAMPLES: [SpinLock<Leaf, Option<Measurement>>; LANES] =
    [const { SpinLock::new(None) }; LANES];

type Measurement = Result<(u64, u32), &'static str>;

struct Worker {
    lane: Lane,
    pages: Vec<DmaSegment>,
    first: u64,
    cpu: usize,
}

pub(crate) fn run(context: &mut ThreadContext) {
    info!("nvme-bench: image marker v1");
    match measure(context) {
        Ok((elapsed, bytes)) => {
            let requests = LANES * BATCH * ROUNDS;
            info!("nvme-bench: native bytes={bytes}");
            info!(
                "nvme-bench: kernel queues={LANES} batch={BATCH} requests={requests} elapsed_ns={elapsed}"
            );
        }
        Err(reason) => warn!("nvme-bench: failed {reason}"),
    }
}

fn measure(context: &mut ThreadContext) -> Measurement {
    if percpu::online_count() != LANES || !time::is_calibrated() {
        return Err("four processors and a calibrated clock are required");
    }

    let started = percpu::online_targets()
        .enumerate()
        .take_while(|&(index, (cpu, _))| {
            thread::spawn_on(context, "nvme-bench", worker, index, cpu).is_ok()
        })
        .count();
    wait_workers(context, &READY, started);
    let start = time::now_ns();
    START.store(
        if started == LANES { RUN } else { ABORT },
        Ordering::Release,
    );
    GATE.wake_all();
    wait_workers(context, &STOPPED, started);
    RETIRE.store(true, Ordering::Release);
    GATE.wake_all();
    wait_workers(context, &FINISHED, started);
    if started != LANES {
        return Err("could not start four NVMe workers");
    }

    let mut finished = start;
    let mut geometry = None;
    for result in &SAMPLES {
        let (stop, bytes) = result.lock_leaf().take().ok_or("missing worker result")??;
        if geometry.is_some_and(|size| size != bytes) {
            return Err("workers disagree on the native block size");
        }
        geometry = Some(bytes);
        finished = finished.max(stop);
    }
    let elapsed = finished
        .checked_sub(start)
        .filter(|&elapsed| elapsed != 0 && time::is_calibrated())
        .ok_or("invalid duration")?;
    Ok((elapsed, geometry.ok_or("missing native block size")?))
}

fn wait_workers(context: &mut ThreadContext, counter: &AtomicUsize, total: usize) {
    while counter.load(Ordering::Acquire) != total {
        CONTROL.wait_unless(context, || counter.load(Ordering::Acquire) == total);
    }
}

fn worker(context: &mut ThreadContext, index: usize) {
    let mut work = Worker::open(index);
    let warmed = work
        .as_mut()
        .map_err(|reason| *reason)
        .and_then(|work| work.batches(WARMUP_ROUNDS));
    READY.fetch_add(1, Ordering::Release);
    CONTROL.wake_one();
    while START.load(Ordering::Acquire) == WAITING {
        GATE.wait_unless(context, || START.load(Ordering::Acquire) != WAITING);
    }
    let sample = if START.load(Ordering::Acquire) == RUN {
        warmed.and_then(|()| {
            let work = work.as_mut().map_err(|reason| *reason)?;
            work.batches(ROUNDS)?;
            Ok((time::now_ns(), work.lane.block_bytes()))
        })
    } else {
        Err("benchmark cancelled")
    };

    STOPPED.fetch_add(1, Ordering::Release);
    CONTROL.wake_one();
    while !RETIRE.load(Ordering::Acquire) {
        GATE.wait_unless(context, || RETIRE.load(Ordering::Acquire));
    }
    let retired = match work {
        Ok(mut work) => work.lane.close(&mut work.pages).map_err(|reason| {
            warn!("nvme: benchmark lane {index} retirement failed: {reason}");
            "lane retirement failed"
        }),
        Err(_) => Ok(()),
    };
    *SAMPLES[index].lock_leaf() = Some(retired.and(sample));
    FINISHED.fetch_add(1, Ordering::Release);
    CONTROL.wake_one();
}

impl Worker {
    fn open(index: usize) -> Result<Self, &'static str> {
        let (cpu, _) = percpu::online_targets()
            .nth(index)
            .ok_or("processor unavailable")?;
        let mut pages = Vec::new();
        pages
            .try_reserve_exact(BATCH)
            .map_err(|_| "DMA allocation failed")?;
        for _ in 0..BATCH {
            let page = allocate_contiguous(1, 1)
                .and_then(DmaSegment::zeroed)
                .ok_or("DMA allocation failed")?;
            pages.push(page);
        }
        let first = nvme::start(index);
        let lane =
            open_lane(index, &mut pages, first..first + BATCH as u64 + 1).map_err(|reason| {
                warn!("nvme: benchmark lane {index} open failed: {reason}");
                "lane open failed"
            })?;
        Ok(Self {
            lane,
            pages,
            first,
            cpu,
        })
    }

    fn batches(&mut self, rounds: usize) -> Result<(), &'static str> {
        let bytes = self.lane.block_bytes();
        for round in 0..rounds {
            if percpu::processor() != self.cpu {
                return Err("NVMe worker migrated away from its lane");
            }
            let lba = self.first + (round & 1) as u64;
            self.lane.read_batch(lba).map_err(|reason| {
                warn!("nvme: benchmark read at LBA {lba} failed: {reason}");
                "batch read failed"
            })?;
            if !nvme::verify(lba, bytes, |index, offset, into| {
                self.pages[index].read_at(offset, into)
            }) {
                return Err("invalid NVMe batch payload");
            }
        }
        Ok(())
    }
}
