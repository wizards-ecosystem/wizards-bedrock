use core::fmt;
use core::sync::atomic::{Ordering, fence};

use pci_config::EnableError;
use virtio::block::queue::{AVAILABLE, DEPTH, PAGES};
use virtio::{Notification, block, common};
use wost::arch::current::pci::{DoorbellRefusal, MappedBar};
use wost::arch::current::vtd;
use wost::mm::DmaSegment;
use wost::mmio::MmioError;

use super::{Common, ProbeError, release, retire_bar};
use crate::pci;
use crate::{iommu, warn};

pub(crate) mod driver;

pub(super) const fn required_features(writable: bool) -> u64 {
    common::VERSION_1
        | common::ACCESS_PLATFORM
        | if writable {
            block::FLUSH
        } else {
            block::READ_ONLY
        }
}

pub(super) const fn supports(features: u64, writable: bool) -> bool {
    let required = required_features(writable);
    features & required == required && (!writable || features & block::READ_ONLY == 0)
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
        warn!("virtio: {at} block requester fence refused: {reason}");
    }
    if let Err(reason) = reset {
        warn!("virtio: {at} block requester reset refused: {reason}");
    }
    if fenced.is_err() {
        return false;
    }
    if !iommu::release_candidate(device, segments) {
        warn!("virtio: {at} block DMA retirement was quarantined");
        return false;
    }
    reset.is_ok()
}

fn admit(
    device: &mut pci::Device,
    mapping: &MappedBar,
    queues: &mut [[DmaSegment; PAGES]],
) -> Result<(), Error> {
    let mut installed = iommu::installed();
    let mut isolation = installed.space(device.at()).ok_or(Error::Isolation)?;
    for queue in queues {
        let (pairs, _) = queue.as_chunks_mut::<2>();
        for [outbound, inbound] in pairs {
            isolation
                .map_segment_for_device_read(outbound)
                .map_err(|_| Error::Isolation)?;
            isolation
                .map_segment_for_device_write(inbound)
                .map_err(|_| Error::Isolation)?;
        }
    }
    let domain = isolation.domain().ok_or(Error::Isolation)?;
    let interrupts = isolation.interrupt_isolation().ok_or(Error::Isolation)?;
    iommu::admit_upstream_bus_master(&domain, &interrupts).map_err(Error::Admission)?;
    device
        .admit_virtio_block_bus_master(mapping, domain, interrupts)
        .map_err(Error::Admission)
}

fn configure_queue(
    registers: &mut Common<'_>,
    notify: Notification,
    count: u16,
    index: u16,
    queue_pages: &[DmaSegment; PAGES],
) -> Result<usize, Error> {
    let outbound = queue_pages[0].address().ok_or(Error::Memory)?.get();
    let inbound = queue_pages[1].address().ok_or(Error::Memory)?.get();
    let base = registers.base;
    let queue = registers.queue(index, count, notify)?;
    if queue.depth < DEPTH {
        return Err(Error::Queue);
    }
    let mapping = &mut *registers.mapping;
    mapping.write_u16(base + common::QUEUE_SIZE, DEPTH)?;
    mapping.write_u16(base + common::QUEUE_MSIX_VECTOR, index)?;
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
        || mapping.read_u16(base + common::QUEUE_MSIX_VECTOR)? != index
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
