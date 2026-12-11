use core::sync::atomic::{AtomicU64, Ordering, fence};

use boot_record::{Fact, Record};
use native_abi::ring::status;
use pci_config::{BARS, Msix, MsixControl};
use virtio::Transport;
use world_tree::{NodeRef, WorldState};
use wost::arch::current::{apic, pci::MappedBar};
use wost::mm::DmaSegment;
use wost::sync::{Leaf, SpinLock, ThreadLock};

use super::{Common, Error, activate, admit, release, retire, retire_bar};
use crate::arch::current::vector;
use crate::arena::Local;
use crate::memory::{DmaLoan, MemoryObject};
use crate::pci::{self, MemoryBarAdmission};
use crate::process::ProcessRef;
use crate::queue::QueueRef;
use crate::thread::ThreadContext;
use crate::world::registry;
use crate::{info, iommu, rank, warn};

static DRIVER: ThreadLock<rank::Storage, Driver> = ThreadLock::new(Driver {
    device: None,
    active: None,
    generation: 0,
});

static INTERRUPTS: AtomicU64 = AtomicU64::new(0);
static INTERRUPT_TARGET: SpinLock<Leaf, Option<QueueRef>> = SpinLock::new(None);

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
    offset: usize,
    loan: DmaLoan,
}

struct Device {
    lease: pci::Device,
    common: MappedBar,
    bars: [Option<MappedBar>; BARS],
    msix: Msix,
    transport: Transport,
    base: usize,
}

pub(crate) fn register(
    context: &mut ThreadContext,
    mut lease: pci::Device,
    common: MappedBar,
    transport: Transport,
    base: usize,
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
    for bar in [notify_bar, table_bar] {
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
    driver.device = Some(Device {
        lease,
        common,
        bars,
        msix,
        transport,
        base,
    });
}

pub(crate) fn available() -> bool {
    DRIVER.lock().device.is_some()
}

pub(crate) fn attach(
    owner: NodeRef,
    world: NodeRef,
    memory: Local<MemoryObject>,
) -> Result<u64, u32> {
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
    let offset = match device.start(loan.pair()) {
        Ok(offset) => offset,
        Err(reason) => {
            warn!(
                "virtio: {} driver admission refused: {reason}",
                device.lease.at()
            );
            if !device.stop(loan.pair()) {
                quarantine(&mut driver);
            }
            return Err(status::IO);
        }
    };
    let domains = iommu::domain_count();
    info!(
        "virtio: {} block driver generation {generation} admitted with {domains} DMA domain(s)",
        device.lease.at()
    );
    if domains >= 2 {
        info!("{}", Record::Fact(Fact::ConcurrentDmaDomains));
    }
    driver.generation = generation;
    driver.active = Some(Active {
        owner,
        world,
        process: None,
        generation,
        offset,
        loan,
    });
    Ok(generation)
}

pub(crate) fn addresses(
    process: ProcessRef,
    queue: QueueRef,
    generation: u64,
) -> Result<(u64, u64), u32> {
    let mut critical = DRIVER.lock();
    let active = live(&mut critical, process, generation)?;
    active.process = Some(process);
    *INTERRUPT_TARGET.lock_leaf() = Some(queue);
    let [outbound, inbound] = active.loan.pair();
    let (Some(outbound), Some(inbound)) = (outbound.address(), inbound.address()) else {
        return Err(status::IO);
    };
    Ok((outbound.get(), inbound.get()))
}

pub(crate) fn notify(process: ProcessRef, generation: u64) -> Result<u64, u32> {
    let mut critical = DRIVER.lock();
    let active = live(&mut critical, process, generation)?;
    if active.process.is_none() {
        return Err(status::DENIED);
    }
    let offset = active.offset;
    let device = critical.device.as_mut().ok_or(status::DEAD)?;
    let doorbell = device
        .bar(device.transport.notify.region.bar())
        .ok_or(status::DEAD)?;
    let before = INTERRUPTS.load(Ordering::Acquire);
    fence(Ordering::SeqCst);
    doorbell.write_u16(offset, 0).map_err(|_| status::IO)?;
    Ok(before)
}

pub(crate) fn on_interrupt() {
    let queue = {
        let target = INTERRUPT_TARGET.lock_leaf();
        let Some(queue) = *target else { return };
        INTERRUPTS.fetch_add(1, Ordering::Release);
        queue
    };
    queue.signal_device_completion();
}

pub(crate) fn interrupt_sequence() -> u64 {
    INTERRUPTS.load(Ordering::Acquire)
}

pub(crate) fn authorized_sequence(process: ProcessRef, generation: u64) -> Result<u64, u32> {
    let mut driver = DRIVER.lock();
    let active = live(&mut driver, process, generation)?;
    (active.process == Some(process))
        .then(interrupt_sequence)
        .ok_or(status::DENIED)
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
    let Some(Active { mut loan, .. }) = driver.active.take_if(|active| matches(active)) else {
        return;
    };
    let target = INTERRUPT_TARGET.lock_leaf().take();
    if let Some(queue) = target {
        INTERRUPTS.fetch_add(1, Ordering::Release);
        queue.signal_device_completion();
    }
    let Some(device) = driver.device.as_mut() else {
        panic!("an active driver lost its PCI device");
    };
    if !device.stop(loan.pair()) {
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

    fn start(&mut self, pair: &mut [DmaSegment; 2]) -> Result<usize, Error> {
        let [outbound, inbound] = pair;
        if !outbound.zero() || !inbound.zero() {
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
        admit(&mut self.lease, &self.common, outbound, inbound)?;
        self.program_interrupt()?;
        let mut registers = Common {
            mapping: &mut self.common,
            base: self.base,
        };
        let offset = activate(&mut registers, self.transport.notify, outbound, inbound)?;
        self.lease
            .set_msix(self.msix, MsixControl::Enabled)
            .ok_or(Error::Interrupt)?;
        Ok(offset)
    }

    fn program_interrupt(&mut self) -> Result<(), Error> {
        let message = iommu::installed()
            .space(self.lease.at())
            .ok_or(Error::Isolation)?
            .route_interrupt(vector::VIRTIO_BLOCK, apic::id())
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
        let entry = table
            .offset_for(0, Msix::ENTRY_BYTES)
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
        Ok(())
    }

    fn stop(&mut self, pair: &mut [DmaSegment; 2]) -> bool {
        let [outbound, inbound] = pair;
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
        retire(&mut self.lease, &mut registers, outbound, inbound) && masked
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
