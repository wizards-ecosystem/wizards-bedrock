use alloc::vec::Vec;
use core::sync::atomic::{AtomicU64, Ordering, fence};

use boot_record::{Fact, Record};
use native_abi::ring::status;
use pci_config::{BARS, Msix, MsixControl};
use virtio::block::queue::PAGES;
use virtio::{Transport, block, common};
use world_tree::{NodeRef, WorldState};
use wost::arch::current::{pci::MappedBar, percpu, vtd::INTERRUPTS_PER_DOMAIN};
use wost::mm::DmaSegment;
use wost::sync::{Leaf, SpinLock, ThreadLock};

use super::{
    Common, Error, REQUIRED_FEATURES, activate, admit, configure_queue, release, retire, retire_bar,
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
use crate::world::registry;
use crate::{info, iommu, rank, warn};

static DRIVER: ThreadLock<rank::Storage, Driver> = ThreadLock::new(Driver {
    device: None,
    active: None,
    generation: 0,
});

static INTERRUPTS: [CompletionSignal; MAX_PROCESSORS] = [const {
    CompletionSignal {
        sequence: AtomicU64::new(0),
        target: SpinLock::new(None),
    }
}; MAX_PROCESSORS];

#[repr(align(64))]
struct CompletionSignal {
    sequence: AtomicU64,
    target: SpinLock<Leaf, Option<QueueRef>>,
}

struct Driver {
    device: Option<Device>,
    active: Option<Active>,
    generation: u64,
}

struct Active {
    owner: NodeRef,
    world: NodeRef,
    process: Option<ProcessRef>,
    generation: u64,
    shards: Vec<Shard>,
    loan: DmaLoan,
}

struct Shard {
    cpu: usize,
    doorbell: usize,
}

struct Device {
    lease: pci::Device,
    common: MappedBar,
    bars: [Option<MappedBar>; BARS],
    msix: Msix,
    transport: Transport,
    base: usize,
    queue_limit: usize,
}

pub(in crate::virtio_pci) fn register(
    context: &mut ThreadContext,
    mut lease: pci::Device,
    common: MappedBar,
    transport: Transport,
    base: usize,
    queues: Queues,
) {
    let mut driver = DRIVER.lock();
    let at = lease.at();
    let common_bar = usize::from(transport.common.bar());
    let Some(msix) = transport.msix.filter(|_| driver.device.is_none()) else {
        release_lease(lease, retire_bar(context, at, common_bar, common));
        return;
    };
    let mut bars = core::array::from_fn(|_| None);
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
        if bar == common_bar || bars[bar].is_some() {
            continue;
        }
        match pci::open_memory_bar(&mut lease, context, bar) {
            MemoryBarAdmission::Admitted(mapping) => bars[bar] = Some(mapping),
            failed => {
                let mut reusable = retire_bar(context, at, common_bar, common)
                    && matches!(failed, MemoryBarAdmission::Refused);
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
        common,
        bars,
        msix,
        transport,
        base,
        queue_limit: 1,
    };
    if config.is_some()
        && let Ok(count) = device.configured_queues()
    {
        device.queue_limit = usize::from(count.min(queues.count).min(msix.vectors())).max(1);
    }
    driver.device = Some(device);
}

pub(crate) fn available() -> bool {
    DRIVER.lock().device.is_some()
}

pub(crate) fn valid_queue_pages(pages: u64) -> bool {
    pages > 0 && pages.is_multiple_of(PAGES as u64) && pages <= (MAX_PROCESSORS * PAGES) as u64
}

pub(crate) fn attach(
    owner: NodeRef,
    world: NodeRef,
    memory: Local<MemoryObject>,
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
    let mut loan = DmaLoan::take(owner, memory).ok_or(status::BAD_HANDLE)?;
    let shards = match device.start(loan.segments()) {
        Ok(shards) => shards,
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
    let count = shards.len();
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
        world,
        process: None,
        generation,
        shards,
        loan,
    });
    Ok((generation, count))
}

pub(crate) fn addresses(
    process: ProcessRef,
    queue: QueueRef,
    generation: u64,
    shard: usize,
) -> Result<(u64, u64), u32> {
    let mut critical = DRIVER.lock();
    let active = live(&mut critical, process, generation)?;
    if shard >= active.shards.len() {
        return Err(status::BAD_HANDLE);
    }
    let (queues, _) = active.loan.segments().as_chunks::<PAGES>();
    let [outbound, inbound] = queues.get(shard).ok_or(status::IO)?;
    let (Some(outbound), Some(inbound)) = (outbound.address(), inbound.address()) else {
        return Err(status::IO);
    };
    if active.process.is_none() {
        active.process = Some(process);
        for shard in &active.shards {
            *INTERRUPTS[shard.cpu].target.lock_leaf() = Some(queue);
        }
    }
    Ok((outbound.get(), inbound.get()))
}

pub(crate) fn notify(process: ProcessRef, generation: u64, index: usize) -> Result<u64, u32> {
    let mut critical = DRIVER.lock();
    let active = live(&mut critical, process, generation)?;
    if active.process.is_none() {
        return Err(status::DENIED);
    }
    let shard = active.shards.get(index).ok_or(status::BAD_HANDLE)?;
    let (cpu, offset) = (shard.cpu, shard.doorbell);
    let device = critical.device.as_mut().ok_or(status::DEAD)?;
    let doorbell = device
        .bar(device.transport.notify.region.bar())
        .ok_or(status::DEAD)?;
    let before = interrupt_sequence(cpu);
    fence(Ordering::SeqCst);
    doorbell
        .write_u16(offset, index as u16)
        .map_err(|_| status::IO)?;
    Ok(before)
}

pub(crate) fn on_interrupt() {
    let Some(signal) = INTERRUPTS.get(percpu::processor()) else {
        return;
    };
    let queue = {
        let target = signal.target.lock_leaf();
        let Some(queue) = *target else { return };
        signal.sequence.fetch_add(1, Ordering::Release);
        queue
    };
    queue.signal_device_completion();
}

pub(crate) fn interrupt_sequence(cpu: usize) -> u64 {
    INTERRUPTS[cpu].sequence.load(Ordering::Acquire)
}

pub(crate) fn authorized_sequence(
    process: ProcessRef,
    generation: u64,
    index: usize,
) -> Result<(usize, u64), u32> {
    let mut driver = DRIVER.lock();
    let active = live(&mut driver, process, generation)?;
    if active.process != Some(process) {
        return Err(status::DENIED);
    }
    let cpu = active.shards.get(index).ok_or(status::BAD_HANDLE)?.cpu;
    Ok((cpu, interrupt_sequence(cpu)))
}

fn live(driver: &mut Driver, process: ProcessRef, generation: u64) -> Result<&mut Active, u32> {
    let active = driver.active.as_mut().ok_or(status::DEAD)?;
    if active.world != process.world()
        || active.generation != generation
        || active.process.is_some_and(|bound| bound != process)
    {
        return Err(status::DENIED);
    }
    if registry::state(process.world()) != Some(WorldState::Live) {
        return Err(status::DEAD);
    }
    Ok(active)
}

pub(crate) fn stop_world(world: NodeRef) {
    stop(|active| active.world == world || active.owner == world);
}

pub(crate) fn stop_process(process: ProcessRef) {
    stop(|active| active.process == Some(process));
}

fn stop(matches: impl FnOnce(&Active) -> bool) {
    let mut driver = DRIVER.lock();
    let Some(Active {
        mut loan, shards, ..
    }) = driver.active.take_if(|active| matches(active))
    else {
        return;
    };
    for shard in shards {
        let signal = &INTERRUPTS[shard.cpu];
        let target = signal.target.lock_leaf().take();
        if let Some(queue) = target {
            signal.sequence.fetch_add(1, Ordering::Release);
            queue.signal_device_completion();
        }
    }
    let Some(device) = driver.device.as_mut() else {
        panic!("an active driver lost its PCI device");
    };
    if !device.stop(loan.segments()) {
        quarantine(&mut driver);
    }
}

impl Device {
    fn bar(&mut self, index: u8) -> Option<&mut MappedBar> {
        if index == self.transport.common.bar() {
            Some(&mut self.common)
        } else {
            self.bars[usize::from(index)].as_mut()
        }
    }

    fn configured_queues(&mut self) -> Result<u16, Error> {
        let config = self.transport.device.ok_or(Error::Queue)?;
        let offset = config
            .offset_for(block::NUM_QUEUES, 2)
            .ok_or(Error::Queue)?;
        let generation = self.common.read_u8(self.base + common::CONFIG_GENERATION)?;
        let count = self
            .bar(config.bar())
            .ok_or(Error::Queue)?
            .read_u16(offset)?;
        if count == 0 || self.common.read_u8(self.base + common::CONFIG_GENERATION)? != generation {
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
        admit(&mut self.lease, &self.common, queues)?;
        self.program_interrupts(&destinations[..shards.len()])?;
        let multiqueue = shards.len() > 1;
        let required = REQUIRED_FEATURES | if multiqueue { block::MULTIQUEUE } else { 0 };
        Common {
            mapping: &mut self.common,
            base: self.base,
        }
        .negotiate(required, 0)?;
        let count = self.common.read_u16(self.base + common::NUM_QUEUES)?;
        let count = count.min(if multiqueue {
            self.configured_queues()?
        } else {
            1
        });
        if usize::from(count) < shards.len() {
            return Err(Error::Queue);
        }
        let mut registers = Common {
            mapping: &mut self.common,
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
        let mut registers = Common {
            mapping: &mut self.common,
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
    for mapping in core::iter::once(device.common).chain(device.bars.into_iter().flatten()) {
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
