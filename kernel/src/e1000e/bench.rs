use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, Ordering};

use e1000e::{BUFFER_PAGES, CompletionSignal, Memory, PAGES, Pair, RX_BUFFERS, TX_BUFFERS};
use native_abi::witness::{
    e1000e::{BATCHES_PER_CPU, GENERATIONS, MEASURED, WARMUP, frame},
    network::{self, BATCH},
};
use wost::arch::current::percpu;
use wost::mm::{DmaSegment, DmaView, allocate_contiguous};
use wost::sync::{Leaf, SpinLock};

use super::{DRIVER, Device, WAITERS, interrupt_sequence};
use crate::thread::{self, ThreadContext};
use crate::wait::WaitQueue;
use crate::{info, time, warn};

const IO_TIMEOUT_NS: u64 = 5_000_000_000;
static WORK: SpinLock<Leaf, Option<Work>> = SpinLock::new(None);
static FINISHED: AtomicBool = AtomicBool::new(false);
static CONTROL: WaitQueue = WaitQueue::new();

struct Work {
    device: Device,
    pages: Vec<DmaSegment>,
    cpu: usize,
    sample: Result<u64, &'static str>,
}

pub(crate) fn run(context: &mut ThreadContext) {
    #[cfg(feature = "e1000e-timings")]
    info!("e1000e-timings: image marker v1");
    if let Err(reason) = measure(context) {
        warn!("e1000e-bench: failed {reason}");
    }
}

fn measure(context: &mut ThreadContext) -> Result<(), &'static str> {
    if percpu::online_count() != GENERATIONS || !time::is_calibrated() {
        return Err("four processors and a calibrated clock are required");
    }
    let mut pages = Vec::new();
    pages
        .try_reserve_exact(PAGES)
        .map_err(|_| "DMA allocation failed")?;
    for _ in 0..PAGES {
        pages.push(
            allocate_contiguous(1, 1)
                .and_then(DmaSegment::zeroed)
                .ok_or("DMA allocation failed")?,
        );
    }

    info!("e1000e-bench: one queue pair active at a time");
    for (index, (cpu, destination)) in percpu::online_targets().enumerate() {
        let mut device = DRIVER
            .lock()
            .device
            .take()
            .ok_or("controller unavailable")?;
        let sample = match device.start(&mut pages, destination) {
            Ok(()) => {
                FINISHED.store(false, Ordering::Relaxed);
                *WORK.lock_leaf() = Some(Work {
                    device,
                    pages: core::mem::take(&mut pages),
                    cpu,
                    sample: Err("worker could not start"),
                });
                if thread::spawn_on(context, "e1000e-bench", worker, index, cpu).is_ok() {
                    while !FINISHED.load(Ordering::Acquire) {
                        CONTROL.wait_unless(context, || FINISHED.load(Ordering::Acquire));
                    }
                }
                let work = WORK
                    .lock_leaf()
                    .take()
                    .unwrap_or_else(|| panic!("the e1000e worker lost its DMA state"));
                device = work.device;
                pages = work.pages;
                work.sample
            }
            Err(reason) => {
                warn!("e1000e-bench: device start failed: {reason}");
                Err("controller startup failed")
            }
        };
        if !device.stop(&mut pages) {
            device.quarantine();
            return Err("controller retirement failed");
        }
        DRIVER.lock().device = Some(device);
        let elapsed = sample?;
        let frames = BATCH * MEASURED;
        info!(
            "e1000e-bench: kernel sample={index} cpu={cpu} queues=1 batch={BATCH} frames={frames} elapsed_ns={elapsed}"
        );
    }
    Ok(())
}

fn worker(context: &mut ThreadContext, index: usize) {
    let mut work = WORK
        .lock_leaf()
        .take()
        .unwrap_or_else(|| panic!("the e1000e worker started without DMA state"));
    #[cfg(feature = "e1000e-timings")]
    super::timings::begin("kernel", work.cpu);
    work.sample = sample(context, &mut work, index);
    #[cfg(feature = "e1000e-timings")]
    super::timings::finish();
    *WORK.lock_leaf() = Some(work);
    FINISHED.store(true, Ordering::Release);
    CONTROL.wake_one();
}

fn sample(context: &mut ThreadContext, work: &mut Work, index: usize) -> Result<u64, &'static str> {
    let mut addresses = [0; PAGES];
    for (address, page) in addresses.iter_mut().zip(&work.pages) {
        *address = page.address().ok_or("DMA address unavailable")?.get();
    }
    let tx = core::array::from_fn::<_, BUFFER_PAGES, _>(|page| addresses[TX_BUFFERS + page]);
    let rx = core::array::from_fn::<_, BUFFER_PAGES, _>(|page| addresses[RX_BUFFERS + page]);
    let mut pair = Pair::new(tx, rx).map_err(|_| "descriptor buffers invalid")?;
    let mut views = Vec::new();
    views
        .try_reserve_exact(PAGES)
        .map_err(|_| "DMA view allocation failed")?;
    for page in &mut work.pages {
        views.push(page.access().ok_or("DMA view unavailable")?);
    }
    let mut pages = Pages(&mut views);
    let mut signal = Signal {
        context,
        device: &mut work.device,
        deadline: 0,
        cpu: work.cpu,
    };
    let first = index * BATCHES_PER_CPU;
    let mut exchange = |batch| {
        let frames: [_; BATCH] = core::array::from_fn(|index| frame(batch, index, false));
        let frames = frames
            .each_ref()
            .map(<[u8; network::FRAME_BYTES]>::as_slice);
        signal.deadline = time::now_ns().saturating_add(IO_TIMEOUT_NS);
        pair.exchange(&mut pages, &frames, &mut signal, |index, received| {
            received == frame(batch, index, true)
        })
        .map_err(|reason| {
            warn!("e1000e-bench: kernel batch {batch} failed: {reason:?}");
            "frame exchange failed"
        })?;
        #[cfg(feature = "e1000e-timings")]
        super::timings::completed();
        Ok::<_, &'static str>(())
    };
    for batch in first..first + WARMUP {
        exchange(batch)?;
    }
    let started = time::now_ns();
    for batch in first + WARMUP..first + BATCHES_PER_CPU {
        exchange(batch)?;
    }
    let elapsed = time::now_ns().saturating_sub(started);
    (elapsed != 0 && time::is_calibrated())
        .then_some(elapsed)
        .ok_or("invalid elapsed time")
}

struct Signal<'a> {
    context: &'a mut ThreadContext,
    device: &'a mut Device,
    deadline: u64,
    cpu: usize,
}

impl CompletionSignal for Signal<'_> {
    type Error = &'static str;

    fn publish(&mut self, receive: u32, transmit: u32) -> Result<u64, Self::Error> {
        if percpu::processor() != self.cpu {
            return Err("worker ran on the wrong processor");
        }
        let sequence = interrupt_sequence();
        self.device
            .publish(Some(receive), Some(transmit))
            .map_err(|_| "tail write failed")?;
        Ok(sequence)
    }

    fn wait(&mut self, after: u64) -> Result<u64, Self::Error> {
        loop {
            let seen = interrupt_sequence();
            if seen != after {
                return Ok(seen);
            }
            if !time::is_calibrated() || time::now_ns() >= self.deadline {
                return Err("completion timed out");
            }
            WAITERS.wait_until(self.context, Some(self.deadline), || {
                interrupt_sequence() != after
            });
            #[cfg(feature = "e1000e-timings")]
            super::timings::dispatched();
        }
    }
}

struct Pages<'views, 'pages>(&'views mut [DmaView<'pages>]);

impl Memory for Pages<'_, '_> {
    fn read(&self, page: usize, offset: usize, bytes: &mut [u8]) -> bool {
        self.0
            .get(page)
            .is_some_and(|page| page.read_at(offset, bytes))
    }

    fn write(&mut self, page: usize, offset: usize, bytes: &[u8]) -> bool {
        self.0
            .get_mut(page)
            .is_some_and(|page| page.write_at(offset, bytes))
    }
}
