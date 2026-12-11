use core::fmt;
use core::sync::atomic::{Ordering, fence};

use pci_config::EnableError;
use virtio::block::queue::{AVAILABLE, DEPTH};
use virtio::{Notification, block, common};
use wost::arch::current::pci::MappedBar;
use wost::arch::current::vtd;
use wost::mm::DmaSegment;
use wost::mmio::MmioError;

use super::{Common, ProbeError, release, retire_bar};
use crate::pci;
use crate::{iommu, warn};

pub(crate) mod driver;

pub(super) const REQUIRED_FEATURES: u64 =
    common::VERSION_1 | common::ACCESS_PLATFORM | block::READ_ONLY;

fn retire(
    device: &mut pci::Device,
    registers: &mut Common<'_>,
    outbound: &mut DmaSegment,
    inbound: &mut DmaSegment,
) -> bool {
    let at = device.at();
    let fenced = device.disable_bus_master_for_retirement();
    let reset = registers.reset();
    if let Err(reason) = fenced {
        warn!("virtio: {at} block requester fence refused: {reason}");
    }
    if let Err(reason) = reset {
        warn!("virtio: {at} block requester reset refused: {reason}");
    }
    if fenced.is_err() {
        return false;
    }
    if !iommu::release_candidate(device, &mut [outbound, inbound]) {
        warn!("virtio: {at} block DMA retirement was quarantined");
        return false;
    }
    reset.is_ok()
}

fn admit(
    device: &mut pci::Device,
    mapping: &MappedBar,
    outbound: &mut DmaSegment,
    inbound: &mut DmaSegment,
) -> Result<(), Error> {
    let mut installed = iommu::installed();
    let mut isolation = installed.space(device.at()).ok_or(Error::Isolation)?;
    isolation
        .map_segment_for_device_read(outbound)
        .map_err(|_| Error::Isolation)?;
    isolation
        .map_segment_for_device_write(inbound)
        .map_err(|_| Error::Isolation)?;
    let domain = isolation.domain().ok_or(Error::Isolation)?;
    let interrupts = isolation.interrupt_isolation().ok_or(Error::Isolation)?;
    iommu::admit_upstream_bus_master(&domain, &interrupts).map_err(Error::Admission)?;
    device
        .admit_virtio_block_bus_master(mapping, domain, interrupts)
        .map_err(Error::Admission)
}

fn activate(
    registers: &mut Common<'_>,
    notify: Notification,
    outbound: &DmaSegment,
    inbound: &DmaSegment,
) -> Result<usize, Error> {
    let outbound = outbound.address().ok_or(Error::Memory)?.get();
    let inbound = inbound.address().ok_or(Error::Memory)?.get();
    registers.negotiate(REQUIRED_FEATURES, 0)?;
    let base = registers.base;
    let count = registers.mapping.read_u16(base + common::NUM_QUEUES)?;
    let queue = registers.queue(0, count, notify)?;
    if queue.depth < DEPTH {
        return Err(Error::Queue);
    }
    let mapping = &mut *registers.mapping;
    mapping.write_u16(base + common::QUEUE_SIZE, DEPTH)?;
    mapping.write_u16(base + common::CONFIG_MSIX_VECTOR, common::NO_VECTOR)?;
    mapping.write_u16(base + common::QUEUE_MSIX_VECTOR, 0)?;
    write_address(mapping, base + common::QUEUE_DESCRIPTORS, outbound)?;
    write_address(
        mapping,
        base + common::QUEUE_AVAILABLE,
        outbound + AVAILABLE as u64,
    )?;
    write_address(mapping, base + common::QUEUE_USED, inbound)?;
    fence(Ordering::Release);
    mapping.write_u16(base + common::QUEUE_ENABLE, 1)?;
    if mapping.read_u16(base + common::QUEUE_SIZE)? != DEPTH
        || mapping.read_u16(base + common::CONFIG_MSIX_VECTOR)? != common::NO_VECTOR
        || mapping.read_u16(base + common::QUEUE_MSIX_VECTOR)? != 0
        || mapping.read_u16(base + common::QUEUE_ENABLE)? != 1
    {
        return Err(Error::Queue);
    }
    let status_register = base + common::DEVICE_STATUS;
    let ready = common::ACKNOWLEDGE | common::DRIVER | common::FEATURES_OK | common::DRIVER_OK;
    mapping.write_u8(status_register, ready)?;
    let status = mapping.read_u8(status_register)?;
    if status & (ready | common::NEEDS_RESET | common::FAILED) != ready {
        return Err(Error::Probe(ProbeError::Status(status)));
    }
    Ok(queue.notify_offset)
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
            Self::Route(error) => write!(formatter, "MSI-X remapping: {error}"),
            Self::Probe(error) => write!(formatter, "{error}"),
            Self::Queue => formatter.write_str("the device refused the split queue"),
        }
    }
}
