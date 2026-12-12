use core::fmt;
use core::sync::atomic::{Ordering, fence};

use pci_config::EnableError;
use virtio::{Notification, block, common, net};
use wost::arch::current::pci::{DoorbellRefusal, MappedBar};
use wost::arch::current::vtd;
use wost::mm::DmaSegment;
use wost::mmio::MmioError;

use super::{Common, ProbeError, release, retire_bar};
use crate::pci;
use crate::{iommu, warn};

pub(crate) mod driver;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Profile {
    Block { writable: bool },
    Network,
}

impl Profile {
    const fn required_features(self) -> u64 {
        common::VERSION_1
            | common::ACCESS_PLATFORM
            | match self {
                Self::Block { writable: true } => block::FLUSH,
                Self::Block { writable: false } => block::READ_ONLY,
                Self::Network => common::EVENT_IDX,
            }
    }

    pub(super) const fn supports(self, features: u64) -> bool {
        let required = self.required_features();
        features & required == required
            && (!matches!(self, Self::Block { writable: true }) || features & block::READ_ONLY == 0)
    }

    const fn pages(self) -> usize {
        match self {
            Self::Block { .. } => block::queue::PAGES,
            Self::Network => net::PAGES,
        }
    }

    pub(super) const fn depth(self) -> u16 {
        match self {
            Self::Block { .. } => block::queue::DEPTH,
            Self::Network => net::DEPTH,
        }
    }

    const fn queues(self) -> usize {
        match self {
            Self::Block { .. } => 1,
            Self::Network => 2,
        }
    }

    const fn available(self) -> usize {
        match self {
            Self::Block { .. } => block::queue::AVAILABLE,
            Self::Network => net::AVAILABLE,
        }
    }

    const fn multiqueue_features(self) -> u64 {
        match self {
            Self::Block { .. } => block::MULTIQUEUE,
            Self::Network => net::MULTIQUEUE | net::CONTROL_QUEUE,
        }
    }

    const fn configured_queues_offset(self) -> u32 {
        match self {
            Self::Block { .. } => block::NUM_QUEUES,
            Self::Network => net::MAX_QUEUE_PAIRS,
        }
    }
}

fn retire(
    device: &mut pci::Device,
    registers: &mut Common<'_>,
    segments: &mut [DmaSegment],
) -> bool {
    let at = device.at();
    let fenced = device.disable_bus_master_for_retirement();
    let reset = registers.reset();
    if let Err(reason) = fenced {
        warn!("virtio: {at} requester fence refused: {reason}");
    }
    if let Err(reason) = reset {
        warn!("virtio: {at} requester reset refused: {reason}");
    }
    if fenced.is_err() {
        return false;
    }
    if !iommu::release_candidate(device, segments) {
        warn!("virtio: {at} DMA retirement was quarantined");
        return false;
    }
    reset.is_ok()
}

fn admit(
    device: &mut pci::Device,
    mapping: &MappedBar,
    pages: &mut [DmaSegment],
    control: Option<&mut [DmaSegment; 2]>,
) -> Result<(), Error> {
    let mut installed = iommu::installed();
    let mut isolation = installed.space(device.at()).ok_or(Error::Isolation)?;
    let (pairs, tail) = pages.as_chunks_mut::<2>();
    if !tail.is_empty() {
        return Err(Error::Memory);
    }
    isolation
        .map_queue_pairs(pairs)
        .map_err(|_| Error::Isolation)?;
    if let Some(control) = control {
        isolation
            .map_queue_pairs(core::slice::from_mut(control))
            .map_err(|_| Error::Isolation)?;
    }
    let domain = isolation.domain().ok_or(Error::Isolation)?;
    let interrupts = isolation.interrupt_isolation().ok_or(Error::Isolation)?;
    iommu::admit_upstream_bus_master(&domain, &interrupts).map_err(Error::Admission)?;
    device
        .admit_virtio_bus_master(mapping, domain, interrupts)
        .map_err(Error::Admission)
}

fn configure_queue(
    registers: &mut Common<'_>,
    notify: Notification,
    count: u16,
    profile: Profile,
    index: u16,
    vector: u16,
    queue_pages: &[DmaSegment],
) -> Result<usize, Error> {
    let depth = profile.depth();
    let outbound = queue_pages[0].address().ok_or(Error::Memory)?.get();
    let inbound = queue_pages[1].address().ok_or(Error::Memory)?.get();
    let base = registers.base;
    let queue = registers.queue(index, count, notify)?;
    if queue.depth < depth {
        return Err(Error::Queue);
    }
    let mapping = &mut *registers.mapping;
    mapping.write_u16(base + common::QUEUE_SIZE, depth)?;
    mapping.write_u16(base + common::QUEUE_MSIX_VECTOR, vector)?;
    write_address(mapping, base + common::QUEUE_DESCRIPTORS, outbound)?;
    write_address(
        mapping,
        base + common::QUEUE_AVAILABLE,
        outbound + profile.available() as u64,
    )?;
    write_address(mapping, base + common::QUEUE_USED, inbound)?;
    fence(Ordering::Release);
    mapping.write_u16(base + common::QUEUE_ENABLE, 1)?;
    if mapping.read_u16(base + common::QUEUE_SIZE)? != depth
        || mapping.read_u16(base + common::QUEUE_MSIX_VECTOR)? != vector
        || mapping.read_u16(base + common::QUEUE_ENABLE)? != 1
    {
        return Err(Error::Queue);
    }
    Ok(queue.notify_offset)
}

fn activate(registers: &mut Common<'_>) -> Result<(), Error> {
    let mapping = &mut *registers.mapping;
    let status_register = registers.base + common::DEVICE_STATUS;
    let ready = common::ACKNOWLEDGE | common::DRIVER | common::FEATURES_OK | common::DRIVER_OK;
    mapping.write_u8(status_register, ready)?;
    let status = mapping.read_u8(status_register)?;
    if status & (ready | common::NEEDS_RESET | common::FAILED) != ready {
        return Err(Error::Probe(ProbeError::Status(status)));
    }
    Ok(())
}

fn write_address(mapping: &mut MappedBar, offset: usize, value: u64) -> Result<(), MmioError> {
    mapping.write_u32(offset, value as u32)?;
    mapping.write_u32(offset + 4, (value >> 32) as u32)
}

#[derive(Clone, Copy, Debug)]
enum Error {
    Admission(EnableError),
    Isolation,
    Memory,
    Interrupt,
    Doorbell(DoorbellRefusal),
    Route(vtd::Error),
    Probe(ProbeError),
    Queue,
}

impl From<ProbeError> for Error {
    fn from(error: ProbeError) -> Self {
        Self::Probe(error)
    }
}

impl From<MmioError> for Error {
    fn from(error: MmioError) -> Self {
        Self::Probe(error.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Admission(error) => write!(formatter, "bus-master admission: {error}"),
            Self::Isolation => formatter.write_str("the DMA domain refused a queue buffer"),
            Self::Memory => formatter.write_str("a queue buffer is unavailable"),
            Self::Interrupt => formatter.write_str("the MSI-X route could not be established"),
            Self::Doorbell(error) => write!(formatter, "queue doorbells: {error}"),
            Self::Route(error) => write!(formatter, "MSI-X remapping: {error}"),
            Self::Probe(error) => write!(formatter, "{error}"),
            Self::Queue => formatter.write_str("the device refused the split queue"),
        }
    }
}
