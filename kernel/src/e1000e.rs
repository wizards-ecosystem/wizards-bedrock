use core::sync::atomic::{AtomicU64, Ordering};

use e1000e::{BUFFER_PAGES, Batch, DESCRIPTORS, PAGES, RX_BUFFERS, TX_BUFFERS};
use native_abi::ring::status;
use world_tree::{NodeRef, WorldState};
use wost::arch::current::percpu;
use wost::mm::slab::Hold;
use wost::sync::{Leaf, SpinLock, ThreadLock};

use crate::arena::Local;
use crate::memory::{DmaLoan, MemoryObject};
use crate::process::{Process, ProcessRef};
use crate::queue::QueueRef;
use crate::thread::ThreadContext;
use crate::wait::WaitQueue;
use crate::world::registry;
use crate::{info, pci, rank, time, warn};

mod device;

#[cfg(feature = "e1000e-witness")]
pub(crate) mod bench;
#[cfg(feature = "e1000e-timings")]
mod timings;

use device::Device;

static DRIVER: ThreadLock<rank::Storage, Driver> = ThreadLock::new(Driver {
    device: None,
    active: None,
    generation: 0,
});
static INTERRUPTS: AtomicU64 = AtomicU64::new(0);
static WAITERS: WaitQueue = WaitQueue::new();
// The ring that waits for the next interrupt.
static RING: SpinLock<Leaf, Option<QueueRef>> = SpinLock::new(None);
const SEQUENCE_MASK: u64 = i64::MAX as u64;
const MAX_BATCH_TIMEOUT_NS: u64 = 5_000_000_000;
const COMPLETION_POLL_NS: u64 = 20_000;
const MAX_COMPLETION_POLLS: usize = 256;

struct Driver {
    device: Option<Device>,
    active: Option<Connection>,
    generation: u64,
}

struct Connection {
    owner: NodeRef,
    target: NodeRef,
    process: Option<(ProcessRef, Hold<Process>)>,
    generation: u64,
    opened: bool,
    cpu: usize,
    loan: DmaLoan,
}

impl Connection {
    fn authorizes(&self, process: ProcessRef, generation: u64) -> Result<(), u32> {
        if generation != self.generation {
            return Err(status::DEAD);
        }
        if process.world() != self.target
            || self
                .process
                .as_ref()
                .is_some_and(|(bound, _)| process != *bound)
        {
            return Err(status::DENIED);
        }
        if registry::state(self.target) != Some(WorldState::Live)
            || self
                .process
                .as_ref()
                .is_some_and(|(_, running)| running.is_ending())
        {
            return Err(status::DEAD);
        }
        Ok(())
    }
}

pub(crate) fn discover(context: &mut ThreadContext) {
    let mut admitted = None;
    let _survey = pci::enumerate(|function| {
        if admitted.is_none() && function.identity() == e1000e::PCI_ID {
            admitted = Device::claim(context, function);
        }
    });
    if let Some(device) = admitted {
        info!("e1000e: {} Intel 82574L with fenced DMA", device.at());
        DRIVER.lock().device = Some(device);
    }
}

pub(crate) fn queue_memory(pages: u64) -> Result<bool, u32> {
    if pages != PAGES as u64 {
        return Err(status::DENIED);
    }
    if DRIVER.lock().device.is_none() {
        return Err(status::UNAVAILABLE);
    }
    Ok(false)
}

pub(crate) fn attach(
    owner: NodeRef,
    target: NodeRef,
    local: Local<MemoryObject>,
    processor: usize,
) -> Result<u64, u32> {
    let (cpu, destination) = percpu::online_targets()
        .nth(processor)
        .ok_or(status::BAD_HANDLE)?;
    let mut driver = DRIVER.lock();
    if driver.active.is_some() {
        return Err(status::BUSY);
    }
    if registry::state(target) != Some(WorldState::Live) {
        return Err(status::DEAD);
    }
    let generation = driver.generation.checked_add(1).ok_or(status::LIMIT)?;
    let device = driver.device.as_mut().ok_or(status::UNAVAILABLE)?;
    let mut loan = DmaLoan::take(owner, target, local)?;
    if loan.segments().len() != PAGES {
        return Err(status::DENIED);
    }
    if let Err(error) = device.start(loan.segments(), destination) {
        warn!(
            "e1000e: {} generation {generation} admission refused: {error}",
            device.at()
        );
        if !device.stop(loan.segments()) {
            quarantine(&mut driver);
        }
        return Err(status::IO);
    }
    info!("e1000e: {} generation {generation} admitted", device.at());
    loan.admit();
    driver.generation = generation;
    driver.active = Some(Connection {
        owner,
        target,
        process: None,
        generation,
        opened: false,
        cpu,
        loan,
    });
    #[cfg(feature = "e1000e-timings")]
    timings::begin("fenced", cpu);
    Ok(generation)
}

pub(crate) fn open_pair(target: NodeRef, generation: u64, shard: usize) -> Result<(), u32> {
    let mut driver = DRIVER.lock();
    let active = driver
        .active
        .as_mut()
        .filter(|active| active.generation == generation)
        .ok_or(status::DEAD)?;
    if active.target != target {
        return Err(status::DENIED);
    }
    if shard != 0 {
        return Err(status::BAD_HANDLE);
    }
    if core::mem::replace(&mut active.opened, true) {
        return Err(status::BUSY);
    }
    Ok(())
}

pub(crate) fn addresses(
    process: ProcessRef,
    generation: u64,
    pair: u64,
) -> Result<(u64, u64), u32> {
    let mut driver = DRIVER.lock();
    let active = driver.active.as_mut().ok_or(status::DEAD)?;
    active.authorizes(process, generation)?;
    let pair = usize::try_from(pair)
        .ok()
        .filter(|pair| *pair < BUFFER_PAGES)
        .ok_or(status::BAD_HANDLE)?;
    let pages = active.loan.segments();
    let tx = pages[TX_BUFFERS + pair].address().ok_or(status::IO)?;
    let rx = pages[RX_BUFFERS + pair].address().ok_or(status::IO)?;
    if active.process.is_none() {
        let (_, running) = process.hold().ok_or(status::DEAD)?;
        if running.is_ending() {
            return Err(status::DEAD);
        }
        active.process = Some((process, running));
    }
    Ok((tx.get(), rx.get()))
}

pub(crate) fn notify(
    process: ProcessRef,
    generation: u64,
    receive: u64,
    transmit: u64,
) -> Result<u64, u32> {
    let tail = |value| match value {
        u64::MAX => Ok(None),
        value if value < DESCRIPTORS as u64 => Ok(Some(value as u32)),
        _ => Err(status::DENIED),
    };
    let (receive, transmit) = (tail(receive)?, tail(transmit)?);
    if receive.is_none() && transmit.is_none() {
        return Err(status::DENIED);
    }
    let mut driver = DRIVER.lock();
    authorize_cpu(&driver, process, generation)?;
    publish(&mut driver, receive, transmit)
}

fn publish(driver: &mut Driver, receive: Option<u32>, transmit: Option<u32>) -> Result<u64, u32> {
    let sequence = interrupt_sequence();
    driver
        .device
        .as_mut()
        .ok_or(status::DEAD)?
        .publish(receive, transmit)
        .map_err(|_| status::IO)?;
    Ok(sequence)
}

fn authorize(driver: &Driver, process: ProcessRef, generation: u64) -> Result<usize, u32> {
    let active = driver.active.as_ref().ok_or(status::DEAD)?;
    active.authorizes(process, generation)?;
    if active.process.is_none() {
        return Err(status::DENIED);
    }
    Ok(active.cpu)
}

fn authorize_cpu(driver: &Driver, process: ProcessRef, generation: u64) -> Result<(), u32> {
    let cpu = authorize(driver, process, generation)?;
    (cpu == percpu::processor())
        .then_some(())
        .ok_or(status::DENIED)
}

pub(crate) fn processor(process: ProcessRef, generation: u64) -> Result<usize, u32> {
    authorize(&DRIVER.lock(), process, generation)
}

pub(crate) fn wait(
    context: &mut ThreadContext,
    process: ProcessRef,
    generation: u64,
    after: u64,
    world_deadline: u64,
) -> Result<u64, u32> {
    let clock = registry::clock(process.world()).ok_or(status::DEAD)?;
    let deadline = clock.to_host_ns(world_deadline);
    loop {
        let seen = {
            let driver = DRIVER.lock();
            authorize_cpu(&driver, process, generation)?;
            interrupt_sequence()
        };
        if seen != after {
            return Ok(seen);
        }
        if !time::is_calibrated() {
            return Err(status::UNAVAILABLE);
        }
        if time::now_ns() >= deadline {
            return Err(status::TIMED_OUT);
        }
        WAITERS.wait_until(context, Some(deadline), || interrupt_sequence() != after);
        #[cfg(feature = "e1000e-timings")]
        timings::dispatched();
    }
}

// Batch waits take a relative timeout and observe descriptor status within the active loan.
pub(crate) fn exchange(
    context: &mut ThreadContext,
    process: ProcessRef,
    generation: u64,
    receive: u64,
    transmit: u64,
    timeout_ns: u64,
) -> Result<u64, u32> {
    if timeout_ns == 0 || timeout_ns > MAX_BATCH_TIMEOUT_NS {
        return Err(status::DENIED);
    }
    if !time::is_calibrated() {
        return Err(status::UNAVAILABLE);
    }
    let receive = u32::try_from(receive).map_err(|_| status::DENIED)?;
    let transmit = u32::try_from(transmit).map_err(|_| status::DENIED)?;
    let batch = Batch::new(receive, transmit).ok_or(status::DENIED)?;
    let clock = registry::clock(process.world()).ok_or(status::DEAD)?;
    let started = clock.to_world_ns(time::now_ns());
    let started = started - started % clock.precision_ns();
    let deadline = clock.to_host_ns(started.saturating_add(timeout_ns));
    let mut driver = DRIVER.lock();
    authorize_cpu(&driver, process, generation)?;
    publish(&mut driver, Some(receive), Some(transmit))?;
    let poll_until = time::now_ns()
        .saturating_add(COMPLETION_POLL_NS)
        .min(deadline);
    let mut polls = MAX_COMPLETION_POLLS;
    loop {
        let sequence = interrupt_sequence();
        let active = driver.active.as_mut().ok_or(status::DEAD)?;
        let pages = active.loan.segments();
        let completed = batch
            .completed(|page, offset, status| {
                pages
                    .get(page)
                    .is_some_and(|page| page.read_at(offset, status))
            })
            .map_err(|_| status::IO)?;
        if completed {
            #[cfg(feature = "e1000e-timings")]
            timings::completed();
            return Ok(sequence);
        }
        drop(driver);
        if !time::is_calibrated() {
            return Err(status::UNAVAILABLE);
        }
        if time::now_ns() >= deadline {
            return Err(status::TIMED_OUT);
        }
        let interrupted = || interrupt_sequence() != sequence;
        while polls != 0 && !interrupted() && time::now_ns() < poll_until && time::is_calibrated() {
            polls -= 1;
            core::hint::spin_loop();
        }
        if !interrupted() {
            WAITERS.wait_until(context, Some(deadline), interrupted);
        }
        #[cfg(feature = "e1000e-timings")]
        timings::dispatched();
        driver = DRIVER.lock();
        authorize_cpu(&driver, process, generation)?;
    }
}

// Under the driver's lock, so a loan that ended cannot leave its ring for the next one. An interrupt
// either advanced the sequence read last here or finds the ring.
pub(crate) fn arm(
    process: ProcessRef,
    ring: QueueRef,
    generation: u64,
    after: u64,
) -> Result<(usize, u64), u32> {
    let driver = DRIVER.lock();
    let cpu = authorize(&driver, process, generation)?;
    if interrupt_sequence() == after {
        *RING.lock_leaf() = Some(ring);
    }
    Ok((cpu, interrupt_sequence()))
}

pub(crate) fn authorized_sequence(process: ProcessRef, generation: u64) -> Result<u64, u32> {
    let driver = DRIVER.lock();
    authorize(&driver, process, generation)?;
    Ok(interrupt_sequence())
}

// The threads that wait on the sequence, and the ring if one waits. Returns how many threads woke.
fn advance() -> usize {
    let ring = {
        let mut ring = RING.lock_leaf();
        INTERRUPTS.fetch_add(1, Ordering::Release);
        ring.take()
    };
    let woken = WAITERS.wake_all();
    if let Some(ring) = ring {
        ring.signal_device_completion();
    }
    woken
}

pub(crate) fn interrupt_sequence() -> u64 {
    INTERRUPTS.load(Ordering::Acquire) & SEQUENCE_MASK
}

pub(crate) fn on_interrupt() {
    #[cfg(feature = "e1000e-timings")]
    let entered = time::now_ns();
    let _woken = advance();
    #[cfg(feature = "e1000e-timings")]
    timings::interrupt(entered, _woken);
}

pub(crate) fn stop_world(world: NodeRef) {
    stop(|active| active.target == world || active.owner == world);
}

pub(crate) fn stop_process(process: ProcessRef) {
    stop(|active| {
        active
            .process
            .as_ref()
            .is_some_and(|(bound, _)| *bound == process)
    });
}

fn stop(matches: impl FnOnce(&Connection) -> bool) {
    let mut driver = DRIVER.lock();
    let Some(mut active) = driver.active.take_if(|active| matches(active)) else {
        return;
    };
    let Some(device) = driver.device.as_mut() else {
        panic!("an active e1000e connection lost its PCI device");
    };
    let _woken = advance();
    if device.stop(active.loan.segments()) {
        info!(
            "e1000e: {} generation {} retired",
            device.at(),
            active.generation
        );
    } else {
        quarantine(&mut driver);
    }
    #[cfg(feature = "e1000e-timings")]
    timings::finish();
}

fn quarantine(driver: &mut Driver) {
    if let Some(device) = driver.device.take() {
        device.quarantine();
    }
}
