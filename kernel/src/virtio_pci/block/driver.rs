use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering};

use boot_record::{Fact, Record};
use native_abi::ring::status;
use pci_config::{BARS, Msix, MsixControl};
use virtio::block::queue::{PAGES, PAIRS};
use virtio::{Transport, block, common};
use world_tree::{NodeRef, WorldState};
use wost::arch::current::{
    pci::{Doorbell, DoorbellBank, DoorbellLoan, MappedBar},
    percpu,
    vtd::INTERRUPTS_PER_DOMAIN,
};
use wost::mm::DmaSegment;
use wost::sync::{Leaf, SpinLock, ThreadLock};

use super::{
    Common, Error, activate, admit, configure_queue, release, required_features, retire,
    retire_bar, supports,
};
use crate::arch::current::vector;
use crate::arena::Local;
use crate::memory::{DmaLoan, MemoryObject};
use crate::pci::{self, MemoryBarAdmission};
use crate::process::ProcessRef;
use crate::processors::MAX_PROCESSORS;
use crate::queue::QueueRef;
use crate::thread::ThreadContext;
use crate::virtio_pci::Queues;
use crate::wait::WaitQueue;
use crate::world::registry;
use crate::{info, iommu, rank, time, warn};

#[cfg(feature = "block-bench")]
pub(crate) mod bench;

static DRIVER: ThreadLock<rank::Storage, Driver> = ThreadLock::new(Driver {
    device: None,
    active: None,
    generation: 0,
});

static DOORBELLS: DoorbellBank<Connection, MAX_PROCESSORS> = DoorbellBank::new();

static INTERRUPTS: [CompletionSignal; MAX_PROCESSORS] = [const {
    CompletionSignal {
        sequence: AtomicU64::new(0),
        target: SpinLock::new(None),
        waiters: WaitQueue::new(),
        #[cfg(feature = "block-bench")]
        producers: AtomicU64::new(0),
    }
}; MAX_PROCESSORS];

#[repr(align(64))]
struct CompletionSignal {
    sequence: AtomicU64,
    target: SpinLock<Leaf, Option<QueueRef>>,
    waiters: WaitQueue,
    #[cfg(feature = "block-bench")]
    producers: AtomicU64,
}

pub(crate) const SEQUENCE_MASK: u64 = i64::MAX as u64;

struct Driver {
    device: Option<Device>,
    active: Option<Active>,
    generation: u64,
}

struct Active {
    owner: NodeRef,
    connection: Connection,
    count: usize,
    doorbells: Doorbells,
    loan: DmaLoan,
}

type Doorbells = DoorbellLoan<'static, Connection, MAX_PROCESSORS>;

#[derive(Clone, Copy)]
struct Connection {
    world: NodeRef,
    process: Option<ProcessRef>,
    generation: u64,
    processors: [usize; MAX_PROCESSORS],
}

impl Connection {
    fn check(&self, process: ProcessRef, generation: u64) -> Result<(), u32> {
        if self.world != process.world()
            || self.generation != generation
            || self.process.is_some_and(|bound| bound != process)
        {
            return Err(status::DENIED);
        }
        if registry::state(process.world()) != Some(WorldState::Live) {
            return Err(status::DEAD);
        }
        Ok(())
    }

    fn check_bound(&self, process: ProcessRef, generation: u64) -> Result<(), u32> {
        self.check(process, generation)?;
        self.process.is_some().then_some(()).ok_or(status::DENIED)
    }
}

struct Shard {
    cpu: usize,
    doorbell: usize,
}

struct Device {
    lease: pci::Device,
    bars: [Option<MappedBar>; BARS],
    msix: Msix,
    transport: Transport,
    base: usize,
    queue_limit: usize,
    writable: bool,
}

pub(in crate::virtio_pci) fn register(
    context: &mut ThreadContext,
    mut lease: pci::Device,
    common: MappedBar,
    transport: Transport,
    base: usize,
    queues: Queues,
    writable: bool,
) {
    let mut driver = DRIVER.lock();
    let at = lease.at();
    let common_bar = usize::from(transport.common.bar());
    let Some(msix) = transport.msix.filter(|_| driver.device.is_none()) else {
        release_lease(lease, retire_bar(context, at, common_bar, common));
        return;
    };
    let mut bars = core::array::from_fn(|_| None);
    bars[common_bar] = Some(common);
    let notify_bar = usize::from(transport.notify.region.bar());
    let table_bar = usize::from(msix.table().bar());
    let config = transport.device.filter(|region| {
        queues.features & block::MULTIQUEUE != 0
            && region.offset_for(block::NUM_QUEUES, 2).is_some()
    });
    for bar in [notify_bar, table_bar]
        .into_iter()
        .chain(config.map(|region| usize::from(region.bar())))
    {
        if bars[bar].is_some() {
            continue;
        }
        match pci::open_memory_bar(&mut lease, context, bar) {
            MemoryBarAdmission::Admitted(mapping) => bars[bar] = Some(mapping),
            failed => {
                let mut reusable = matches!(failed, MemoryBarAdmission::Refused);
                for (bar, mapping) in bars.into_iter().enumerate() {
                    if let Some(mapping) = mapping {
                        reusable &= retire_bar(context, at, bar, mapping);
                    }
                }
                release_lease(lease, reusable);
                return;
            }
        }
    }
    let mut device = Device {
        lease,
        bars,
        msix,
        transport,
        base,
        queue_limit: 1,
        writable,
    };
    if config.is_some()
        && let Ok(count) = device.configured_queues()
    {
        device.queue_limit = usize::from(count.min(queues.count).min(msix.vectors())).max(1);
    }
    driver.device = Some(device);
}

pub(crate) fn writable() -> Option<bool> {
    DRIVER.lock().device.as_ref().map(|device| device.writable)
}

pub(crate) fn valid_queue_pages(pages: u64) -> bool {
    pages > 0 && pages.is_multiple_of(PAGES as u64) && pages <= (MAX_PROCESSORS * PAGES) as u64
}

pub(crate) fn attach(
    owner: NodeRef,
    world: NodeRef,
    memory: Local<MemoryObject>,
    write: bool,
) -> Result<(u64, usize), u32> {
    let mut driver = DRIVER.lock();
    if driver.active.is_some() {
        return Err(status::BUSY);
    }
    if registry::state(world) != Some(WorldState::Live) {
        return Err(status::DEAD);
    }
    let generation = driver.generation.checked_add(1).ok_or(status::LIMIT)?;
    let device = driver.device.as_mut().ok_or(status::UNAVAILABLE)?;
    if write != device.writable {
        return Err(status::DENIED);
    }
    let mut loan = DmaLoan::take(owner, memory).ok_or(status::BAD_HANDLE)?;
    let ready = device
        .start(loan.segments())
        .and_then(|shards| device.lend_doorbells(world, generation, &shards));
    let (doorbells, connection, count) = match ready {
        Ok(ready) => ready,
        Err(reason) => {
            warn!(
                "virtio: {} driver admission refused: {reason}",
                device.lease.at()
            );
            if !device.stop(loan.segments()) {
                quarantine(&mut driver);
            }
            return Err(status::IO);
        }
    };
    let domains = iommu::domain_count();
    info!(
        "virtio: {} block driver generation {generation} admitted with {domains} DMA domain(s), {count} queue(s)",
        device.lease.at()
    );
    if domains >= 2 {
        info!("{}", Record::Fact(Fact::ConcurrentDmaDomains));
    }
    if count > 1 && count == percpu::online_count() {
        info!("{}", Record::Fact(Fact::VirtioBlockShards));
    }
    driver.generation = generation;
    driver.active = Some(Active {
        owner,
        connection,
        count,
        doorbells,
        loan,
    });
    Ok((generation, count))
}

pub(crate) fn addresses(
    process: ProcessRef,
    queue: QueueRef,
    generation: u64,
    shard: usize,
    pair: u64,
) -> Result<(u64, u64), u32> {
    let mut critical = DRIVER.lock();
    let active = live(&mut critical, process, generation)?;
    if shard >= active.count || pair >= PAIRS as u64 {
        return Err(status::BAD_HANDLE);
    }
    let (queues, _) = active.loan.segments().as_chunks::<PAGES>();
    let queue_pages = queues.get(shard).ok_or(status::IO)?;
    let offset = pair as usize * 2;
    let [outbound, inbound, ..] = &queue_pages[offset..] else {
        return Err(status::IO);
    };
    let (Some(outbound), Some(inbound)) = (outbound.address(), inbound.address()) else {
        return Err(status::IO);
    };
    if active.connection.process.is_none() {
        active.connection.process = Some(process);
        for &cpu in &active.connection.processors[..active.count] {
            *INTERRUPTS[cpu].target.lock_leaf() = Some(queue);
        }
        active.doorbells.set(active.connection);
    }
    Ok((outbound.get(), inbound.get()))
}

pub(crate) fn notify(process: ProcessRef, generation: u64, index: usize) -> Result<u64, u32> {
    access_shard(process, generation, index, |cpu, doorbell| {
        #[cfg(feature = "block-bench")]
        INTERRUPTS[cpu]
            .producers
            .fetch_or(1 << percpu::processor(), Ordering::Relaxed);
        let before = interrupt_sequence(cpu);
        doorbell.ring();
        before
    })
}

pub(crate) fn on_interrupt() {
    let Some(signal) = INTERRUPTS.get(percpu::processor()) else {
        return;
    };
    let target = {
        let target = signal.target.lock_leaf();
        signal.sequence.fetch_add(1, Ordering::Release);
        *target
    };
    signal.waiters.wake_one();
    if let Some(target) = target {
        target.signal_device_completion();
    }
}

pub(crate) fn interrupt_sequence(cpu: usize) -> u64 {
    INTERRUPTS[cpu].sequence.load(Ordering::Acquire)
}

pub(crate) fn authorized_sequence(
    process: ProcessRef,
    generation: u64,
    index: usize,
) -> Result<(usize, u64), u32> {
    access_shard(process, generation, index, |cpu, _| {
        (cpu, interrupt_sequence(cpu))
    })
}

pub(crate) fn wait(
    context: &mut ThreadContext,
    process: ProcessRef,
    generation: u64,
    shard: usize,
    after: u64,
    world_deadline: u64,
) -> Result<u64, u32> {
    let clock = registry::clock(process.world()).ok_or(status::DEAD)?;
    let deadline = clock.to_host_ns(world_deadline);
    loop {
        if process.is_ending() {
            return Err(status::DEAD);
        }
        let (cpu, sequence) = authorized_sequence(process, generation, shard)?;
        let sequence = sequence & SEQUENCE_MASK;
        if sequence != after {
            INTERRUPTS[cpu].waiters.wake_one();
            return Ok(sequence);
        }
        if !time::is_calibrated() {
            return Err(status::UNAVAILABLE);
        }
        if time::now_ns() >= deadline {
            return Err(status::TIMED_OUT);
        }
        INTERRUPTS[cpu]
            .waiters
            .wait_until(context, Some(deadline), || {
                interrupt_sequence(cpu) & SEQUENCE_MASK != after
            });
    }
}

fn access_shard<R>(
    process: ProcessRef,
    generation: u64,
    index: usize,
    apply: impl FnOnce(usize, Doorbell<'_>) -> R,
) -> Result<R, u32> {
    if let Some(result) = DOORBELLS.access(index, |connection, doorbell| {
        connection.check_bound(process, generation)?;
        Ok(apply(connection.processors[index], doorbell))
    }) {
        return result;
    }
    let mut driver = DRIVER.lock();
    let active = driver.active.as_mut().ok_or(status::DEAD)?;
    active.connection.check_bound(process, generation)?;
    Err(status::BAD_HANDLE)
}

fn live(driver: &mut Driver, process: ProcessRef, generation: u64) -> Result<&mut Active, u32> {
    let active = driver.active.as_mut().ok_or(status::DEAD)?;
    active.connection.check(process, generation)?;
    Ok(active)
}

pub(crate) fn stop_world(world: NodeRef) {
    stop(|active| active.connection.world == world || active.owner == world);
}

pub(crate) fn stop_process(process: ProcessRef) {
    stop(|active| active.connection.process == Some(process));
}

fn stop(matches: impl FnOnce(&Active) -> bool) {
    let mut driver = DRIVER.lock();
    let Some(Active {
        mut loan,
        connection,
        count,
        doorbells,
        ..
    }) = driver.active.take_if(|active| matches(active))
    else {
        return;
    };
    let Some(device) = driver.device.as_mut() else {
        panic!("an active driver lost its PCI device");
    };
    device.return_notify_bar(doorbells.reclaim());
    #[cfg(feature = "block-bench")]
    let mut producers = 0;
    for &cpu in &connection.processors[..count] {
        let signal = &INTERRUPTS[cpu];
        #[cfg(feature = "block-bench")]
        {
            producers |= signal.producers.swap(0, Ordering::Relaxed);
        }
        let target = signal.target.lock_leaf().take();
        signal.sequence.fetch_add(1, Ordering::Release);
        signal.waiters.wake_all();
        if let Some(target) = target {
            target.signal_device_completion();
        }
    }
    let stopped = device.stop(loan.segments());
    #[cfg(feature = "block-bench")]
    if stopped {
        info!("block-bench: fenced processors={producers:#x}");
    } else {
        warn!("block-bench: failed fenced device retirement");
    }
    if !stopped {
        quarantine(&mut driver);
    }
}

impl Device {
    fn bar(&mut self, index: u8) -> Option<&mut MappedBar> {
        self.bars[usize::from(index)].as_mut()
    }

    fn configured_queues(&mut self) -> Result<u16, Error> {
        let config = self.transport.device.ok_or(Error::Queue)?;
        let offset = config
            .offset_for(block::NUM_QUEUES, 2)
            .ok_or(Error::Queue)?;
        let common = usize::from(self.transport.common.bar());
        let generation_offset = self.base + common::CONFIG_GENERATION;
        let generation = self.bars[common]
            .as_ref()
            .ok_or(Error::Queue)?
            .read_u8(generation_offset)?;
        let count = self
            .bar(config.bar())
            .ok_or(Error::Queue)?
            .read_u16(offset)?;
        let current = self.bars[common]
            .as_ref()
            .ok_or(Error::Queue)?
            .read_u8(generation_offset)?;
        if count == 0 || current != generation {
            return Err(Error::Queue);
        }
        Ok(count)
    }

    fn start(&mut self, segments: &mut [DmaSegment]) -> Result<Vec<Shard>, Error> {
        let (queues, tail) = segments.as_chunks_mut::<PAGES>();
        if !tail.is_empty() {
            return Err(Error::Memory);
        }
        let limit = self
            .queue_limit
            .min(queues.len())
            .min(INTERRUPTS_PER_DOMAIN);
        let mut shards = Vec::new();
        shards.try_reserve_exact(limit).map_err(|_| Error::Memory)?;
        let mut destinations = [0; INTERRUPTS_PER_DOMAIN];
        for (cpu, destination) in percpu::online_targets()
            .filter(|&(cpu, _)| cpu < MAX_PROCESSORS)
            .take(limit)
        {
            destinations[shards.len()] = destination;
            shards.push(Shard { cpu, doorbell: 0 });
        }
        if shards.is_empty() {
            return Err(Error::Queue);
        }
        let queues = &mut queues[..shards.len()];
        if !queues.as_flattened_mut().iter_mut().all(DmaSegment::zero) {
            return Err(Error::Memory);
        }
        self.lease
            .set_msix(self.msix, MsixControl::Masked)
            .ok_or(Error::Interrupt)?;
        if !matches!(
            iommu::establish(&self.lease),
            iommu::EstablishOutcome::Established
        ) {
            return Err(Error::Isolation);
        }
        let common_bar = usize::from(self.transport.common.bar());
        let mapping = self.bars[common_bar].as_ref().ok_or(Error::Queue)?;
        admit(&mut self.lease, mapping, queues)?;
        self.program_interrupts(&destinations[..shards.len()])?;
        let multiqueue = shards.len() > 1;
        let required =
            required_features(self.writable) | if multiqueue { block::MULTIQUEUE } else { 0 };
        let mapping = self.bars[common_bar].as_mut().ok_or(Error::Queue)?;
        let offered = Common {
            mapping,
            base: self.base,
        }
        .negotiate(required, 0)?;
        if !supports(offered, self.writable) {
            return Err(Error::Probe(super::ProbeError::Features(required)));
        }
        let count = mapping.read_u16(self.base + common::NUM_QUEUES)?;
        let count = count.min(if multiqueue {
            self.configured_queues()?
        } else {
            1
        });
        if usize::from(count) < shards.len() {
            return Err(Error::Queue);
        }
        let mut registers = Common {
            mapping: self.bars[common_bar].as_mut().ok_or(Error::Queue)?,
            base: self.base,
        };
        let config_vector = self.base + common::CONFIG_MSIX_VECTOR;
        registers
            .mapping
            .write_u16(config_vector, common::NO_VECTOR)?;
        if registers.mapping.read_u16(config_vector)? != common::NO_VECTOR {
            return Err(Error::Interrupt);
        }
        for (index, (shard, queue)) in shards.iter_mut().zip(queues).enumerate() {
            shard.doorbell = configure_queue(
                &mut registers,
                self.transport.notify,
                count,
                index as u16,
                queue,
            )?;
        }
        activate(&mut registers)?;
        self.lease
            .set_msix(self.msix, MsixControl::Enabled)
            .ok_or(Error::Interrupt)?;
        Ok(shards)
    }

    fn lend_doorbells(
        &mut self,
        world: NodeRef,
        generation: u64,
        shards: &[Shard],
    ) -> Result<(Doorbells, Connection, usize), Error> {
        let mut connection = Connection {
            world,
            generation,
            process: None,
            processors: [0; MAX_PROCESSORS],
        };
        let mut offsets = [0; MAX_PROCESSORS];
        for (index, shard) in shards.iter().enumerate() {
            connection.processors[index] = shard.cpu;
            offsets[index] = shard.doorbell;
        }
        let count = shards.len();
        let bar = &mut self.bars[usize::from(self.transport.notify.region.bar())];
        let doorbells = DOORBELLS
            .lend(bar, &offsets[..count], connection)
            .map_err(Error::Doorbell)?;
        Ok((doorbells, connection, count))
    }

    fn return_notify_bar(&mut self, bar: MappedBar) {
        let slot = &mut self.bars[usize::from(self.transport.notify.region.bar())];
        assert!(slot.is_none(), "a loaned notify BAR was replaced");
        *slot = Some(bar);
    }

    fn program_interrupts(&mut self, destinations: &[u32]) -> Result<(), Error> {
        let messages = iommu::installed()
            .space(self.lease.at())
            .ok_or(Error::Isolation)?
            .route_interrupts(vector::VIRTIO_BLOCK, destinations)
            .map_err(Error::Route)?;
        let table = self.msix.table();
        let vectors = self.msix.vectors();
        let registers = self.bar(table.bar()).ok_or(Error::Interrupt)?;
        for index in 0..vectors {
            let relative = u32::from(index) * Msix::ENTRY_BYTES;
            let entry = table
                .offset_for(relative, Msix::ENTRY_BYTES)
                .ok_or(Error::Interrupt)?;
            registers.write_u32(entry + 12, 1)?;
            if registers.read_u32(entry + 12)? & 1 == 0 {
                return Err(Error::Interrupt);
            }
        }
        for (index, message) in messages.enumerate() {
            let entry = table
                .offset_for(index as u32 * Msix::ENTRY_BYTES, Msix::ENTRY_BYTES)
                .ok_or(Error::Interrupt)?;
            registers.write_u32(entry, message.address)?;
            registers.write_u32(entry + 4, 0)?;
            registers.write_u32(entry + 8, message.data)?;
            if registers.read_u32(entry)? != message.address
                || registers.read_u32(entry + 4)? != 0
                || registers.read_u32(entry + 8)? != message.data
            {
                return Err(Error::Interrupt);
            }
            registers.write_u32(entry + 12, 0)?;
            if registers.read_u32(entry + 12)? & 1 != 0 {
                return Err(Error::Interrupt);
            }
        }
        Ok(())
    }

    fn stop(&mut self, segments: &mut [DmaSegment]) -> bool {
        let masked = self
            .lease
            .set_msix(self.msix, MsixControl::Disabled)
            .is_some();
        if !masked {
            warn!(
                "virtio: {} MSI-X shutdown could not be confirmed",
                self.lease.at()
            );
        }
        let Some(mapping) = self.bars[usize::from(self.transport.common.bar())].as_mut() else {
            return false;
        };
        let mut registers = Common {
            mapping,
            base: self.base,
        };
        retire(&mut self.lease, &mut registers, segments) && masked
    }
}

fn quarantine(driver: &mut Driver) {
    let Some(device) = driver.device.take() else {
        return;
    };
    pci::retain_failed_release(device.lease);
    for mapping in device.bars.into_iter().flatten() {
        pci::retain_mapping(pci::MappingQuarantine::Bar {
            _bar: mapping.into_releasable(),
        });
    }
}

fn release_lease(lease: pci::Device, reusable: bool) {
    if !reusable {
        pci::retain_failed_release(lease);
        return;
    }
    let _released = release(lease);
}
