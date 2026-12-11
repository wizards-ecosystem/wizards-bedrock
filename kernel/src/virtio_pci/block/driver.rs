use core::sync::atomic::{Ordering, fence};

use boot_record::{Fact, Record};
use native_abi::ring::status;
use virtio::Transport;
use world_tree::{NodeRef, WorldState};
use wost::arch::current::pci::MappedBar;
use wost::mm::DmaSegment;
use wost::sync::ThreadLock;

use super::{Common, Error, activate, admit, release, retire, retire_bar};
use crate::arena::Local;
use crate::memory::{DmaLoan, MemoryObject};
use crate::pci::{self, MemoryBarAdmission};
use crate::process::ProcessRef;
use crate::thread::ThreadContext;
use crate::world::registry;
use crate::{info, iommu, rank, warn};

static DRIVER: ThreadLock<rank::Storage, Driver> = ThreadLock::new(Driver {
    device: None,
    active: None,
    generation: 0,
});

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
    notify: Option<MappedBar>,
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
    if driver.device.is_some() {
        release_lease(lease, retire_bar(context, at, common_bar, common));
        return;
    }
    let notify_bar = usize::from(transport.notify.region.bar());
    let notify = if notify_bar == common_bar {
        None
    } else {
        match pci::open_memory_bar(&mut lease, context, notify_bar) {
            MemoryBarAdmission::Admitted(mapping) => Some(mapping),
            failed => {
                let released = retire_bar(context, at, common_bar, common);
                release_lease(
                    lease,
                    released && matches!(failed, MemoryBarAdmission::Refused),
                );
                return;
            }
        }
    };
    driver.device = Some(Device {
        lease,
        common,
        notify,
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

pub(crate) fn addresses(process: ProcessRef, generation: u64) -> Result<(u64, u64), u32> {
    let mut critical = DRIVER.lock();
    let active = live(&mut critical, process, generation)?;
    active.process = Some(process);
    let [outbound, inbound] = active.loan.pair();
    let (Some(outbound), Some(inbound)) = (outbound.address(), inbound.address()) else {
        return Err(status::IO);
    };
    Ok((outbound.get(), inbound.get()))
}

pub(crate) fn notify(process: ProcessRef, generation: u64) -> Result<(), u32> {
    let mut critical = DRIVER.lock();
    let active = live(&mut critical, process, generation)?;
    if active.process.is_none() {
        return Err(status::DENIED);
    }
    let offset = active.offset;
    let device = critical.device.as_mut().ok_or(status::DEAD)?;
    let doorbell = device.notify.as_mut().unwrap_or(&mut device.common);
    fence(Ordering::SeqCst);
    doorbell.write_u16(offset, 0).map_err(|_| status::IO)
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
    let Some(device) = driver.device.as_mut() else {
        panic!("an active driver lost its PCI device");
    };
    if !device.stop(loan.pair()) {
        quarantine(&mut driver);
    }
}

impl Device {
    fn start(&mut self, pair: &mut [DmaSegment; 2]) -> Result<usize, Error> {
        let [outbound, inbound] = pair;
        if !outbound.zero() || !inbound.zero() {
            return Err(Error::Memory);
        }
        if !matches!(
            iommu::establish(&self.lease),
            iommu::EstablishOutcome::Established
        ) {
            return Err(Error::Isolation);
        }
        admit(&mut self.lease, &self.common, outbound, inbound)?;
        let mut registers = Common {
            mapping: &mut self.common,
            base: self.base,
        };
        activate(&mut registers, self.transport.notify, outbound, inbound)
    }

    fn stop(&mut self, pair: &mut [DmaSegment; 2]) -> bool {
        let [outbound, inbound] = pair;
        let mut registers = Common {
            mapping: &mut self.common,
            base: self.base,
        };
        retire(&mut self.lease, &mut registers, outbound, inbound)
    }
}

fn quarantine(driver: &mut Driver) {
    let Some(device) = driver.device.take() else {
        return;
    };
    pci::retain_failed_release(device.lease);
    pci::retain_mapping(pci::MappingQuarantine::Bar {
        _bar: device.common.into_releasable(),
    });
    if let Some(notify) = device.notify {
        pci::retain_mapping(pci::MappingQuarantine::Bar {
            _bar: notify.into_releasable(),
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
