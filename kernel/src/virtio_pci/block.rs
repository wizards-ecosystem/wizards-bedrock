use core::fmt;
use core::sync::atomic::{Ordering, fence};

use pci_config::EnableError;
use timebase::PollLimit;
use virtio::{Notification, Transport, block, common, split};
use wost::arch::current::pci::MappedBar;
use wost::mm::{self, DmaSegment};
use wost::mmio::MmioError;

use super::{Common, ProbeError, clock_ns, retire_bar};
use crate::pci::{self, MemoryBarAdmission};
use crate::thread::ThreadContext;
use crate::{iommu, warn};

const QUEUE_DEPTH: u16 = 4;
const AVAILABLE: usize = QUEUE_DEPTH as usize * split::DESCRIPTOR_BYTES;
const REQUEST: usize = AVAILABLE + 16;
const DATA: usize = 64;
const STATUS: usize = DATA + block::SECTOR_BYTES as usize;
const COMPLETION_BYTES: u32 = block::SECTOR_BYTES + 1;

#[derive(Clone, Copy, Debug)]
pub(super) enum ReadOutcome {
    Read {
        all_zero: bool,
        active_domains: usize,
    },
    Refused,
    Retained,
}

pub(super) fn read(
    context: &mut ThreadContext,
    device: &mut pci::Device,
    transport: Transport,
    common: &mut MappedBar,
    base: usize,
) -> ReadOutcome {
    let at = device.at();
    let index = transport.notify.region.bar();
    let mut extra = if index == transport.common.bar() {
        None
    } else {
        match pci::open_memory_bar(device, context, usize::from(index)) {
            MemoryBarAdmission::Admitted(mapping) => Some(mapping),
            MemoryBarAdmission::Refused => return ReadOutcome::Refused,
            MemoryBarAdmission::Quarantined => return ReadOutcome::Retained,
        }
    };
    let mut registers = Common {
        mapping: common,
        base,
    };
    let outcome = transfer(device, &mut registers, transport.notify, extra.as_mut());
    if let Some(mapping) = extra
        && !retire_bar(context, at, usize::from(index), mapping)
    {
        return ReadOutcome::Retained;
    }
    outcome
}

fn transfer(
    device: &mut pci::Device,
    registers: &mut Common<'_>,
    notify: Notification,
    extra: Option<&mut MappedBar>,
) -> ReadOutcome {
    let at = device.at();
    let Some(mut buffers) = Buffers::new() else {
        warn!("virtio: {at} could not allocate a block request");
        return ReadOutcome::Refused;
    };
    match iommu::establish(device) {
        iommu::EstablishOutcome::Established => {}
        iommu::EstablishOutcome::Unavailable => return ReadOutcome::Refused,
        iommu::EstablishOutcome::Quarantined => return ReadOutcome::Retained,
    }
    let result = buffers
        .admit(device, registers.mapping)
        .and_then(|()| buffers.submit(registers, notify, extra));
    let active_domains = iommu::domain_count();
    if let Err(reason) = result {
        warn!("virtio: {at} block read refused: {reason}");
    }
    let fenced = device.disable_bus_master_for_retirement();
    let reset = registers.reset();
    if let Err(reason) = fenced {
        warn!("virtio: {at} block requester fence refused: {reason}");
    }
    if let Err(reason) = reset {
        warn!("virtio: {at} block requester reset refused: {reason}");
    }
    if fenced.is_err() || reset.is_err() {
        return ReadOutcome::Retained;
    }
    if !buffers.revoke(at) || !iommu::release_candidate(device) {
        warn!("virtio: {at} block DMA retirement was quarantined");
        return ReadOutcome::Retained;
    }
    if let Ok(all_zero) = result {
        ReadOutcome::Read {
            all_zero,
            active_domains,
        }
    } else {
        ReadOutcome::Refused
    }
}

#[derive(Debug)]
struct Buffers {
    outbound: DmaSegment,
    inbound: DmaSegment,
}

impl Buffers {
    fn new() -> Option<Self> {
        let mut outbound = DmaSegment::zeroed(mm::allocate_contiguous(1, 1)?)?;
        let mut inbound = DmaSegment::zeroed(mm::allocate_contiguous(1, 1)?)?;
        let out = outbound.address()?.get();
        let input = inbound.address()?.get();
        let header = split::descriptor(out + REQUEST as u64, block::REQUEST_BYTES, false, Some(1));
        let data = split::descriptor(input + DATA as u64, block::SECTOR_BYTES, true, Some(2));
        let status = split::descriptor(input + STATUS as u64, 1, true, None);
        let ready = outbound.write_at(0, &header)
            && outbound.write_at(split::DESCRIPTOR_BYTES, &data)
            && outbound.write_at(2 * split::DESCRIPTOR_BYTES, &status)
            && outbound.write_at(AVAILABLE, &split::NO_INTERRUPT.to_le_bytes())
            && outbound.write_at(AVAILABLE + 2, &1u16.to_le_bytes())
            && outbound.write_at(REQUEST, &block::read_request(0))
            && inbound.write_at(DATA, &[0xa5; block::SECTOR_BYTES as usize])
            && inbound.write_at(STATUS, &[u8::MAX]);
        ready.then_some(Self { outbound, inbound })
    }

    fn admit(&mut self, device: &mut pci::Device, mapping: &MappedBar) -> Result<(), Error> {
        let mut installed = iommu::installed();
        let mut isolation = installed
            .as_mut()
            .and_then(|unit| unit.space(device.at()))
            .ok_or(Error::Isolation)?;
        isolation
            .map_segment_for_device_read(&mut self.outbound)
            .map_err(|_| Error::Isolation)?;
        isolation
            .map_segment_for_device_write(&mut self.inbound)
            .map_err(|_| Error::Isolation)?;
        let domain = isolation.domain().ok_or(Error::Isolation)?;
        let interrupts = isolation.interrupt_isolation().ok_or(Error::Isolation)?;
        iommu::admit_upstream_bus_master(&domain, &interrupts).map_err(Error::Admission)?;
        device
            .admit_virtio_block_bus_master(mapping, domain, interrupts)
            .map_err(Error::Admission)
    }

    fn submit(
        &self,
        registers: &mut Common<'_>,
        notify: Notification,
        extra: Option<&mut MappedBar>,
    ) -> Result<bool, Error> {
        let outbound = self.outbound.address().ok_or(Error::Memory)?.get();
        let inbound = self.inbound.address().ok_or(Error::Memory)?.get();
        registers.negotiate(
            common::VERSION_1 | common::ACCESS_PLATFORM,
            block::READ_ONLY,
        )?;
        let base = registers.base;
        let count = registers.mapping.read_u16(base + common::NUM_QUEUES)?;
        let queue = registers.queue(0, count, notify)?;
        if queue.depth < QUEUE_DEPTH {
            return Err(Error::Queue);
        }
        let mapping = &mut *registers.mapping;
        mapping.write_u16(base + common::QUEUE_SIZE, QUEUE_DEPTH)?;
        write_address(mapping, base + common::QUEUE_DESCRIPTORS, outbound)?;
        write_address(
            mapping,
            base + common::QUEUE_AVAILABLE,
            outbound + AVAILABLE as u64,
        )?;
        write_address(mapping, base + common::QUEUE_USED, inbound)?;
        fence(Ordering::Release);
        mapping.write_u16(base + common::QUEUE_ENABLE, 1)?;
        if mapping.read_u16(base + common::QUEUE_SIZE)? != QUEUE_DEPTH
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
        extra.unwrap_or(mapping).write_u16(queue.notify_offset, 0)?;
        self.complete()
    }

    fn complete(&self) -> Result<bool, Error> {
        let mut limit = PollLimit::after_ms(clock_ns(), 500, 500_000);
        while limit.permit(clock_ns()) {
            let mut index = [0; 2];
            if !self.inbound.read_at(split::USED_INDEX, &mut index) {
                return Err(Error::Memory);
            }
            if index == [0, 0] {
                core::hint::spin_loop();
                continue;
            }
            if u16::from_le_bytes(index) != 1 {
                return Err(Error::Completion);
            }
            fence(Ordering::Acquire);
            let mut element = [0; 8];
            let mut status = [u8::MAX];
            let mut data = [0; block::SECTOR_BYTES as usize];
            if !self.inbound.read_at(split::USED_ELEMENT, &mut element)
                || !self.inbound.read_at(STATUS, &mut status)
                || !self.inbound.read_at(DATA, &mut data)
            {
                return Err(Error::Memory);
            }
            let [a, b, c, d, e, f, g, h] = element;
            if u32::from_le_bytes([a, b, c, d]) != 0
                || u32::from_le_bytes([e, f, g, h]) != COMPLETION_BYTES
                || status != [block::STATUS_OK]
            {
                return Err(Error::Completion);
            }
            return Ok(data.iter().all(|byte| *byte == 0));
        }
        Err(Error::Timeout)
    }

    fn revoke(&mut self, function: pci_config::Address) -> bool {
        let mut installed = iommu::installed();
        let Some(mut isolation) = installed.as_mut().and_then(|unit| unit.space(function)) else {
            return false;
        };
        let outbound =
            !self.outbound.has_mapping() || isolation.unmap_segment(&mut self.outbound).is_ok();
        let inbound =
            !self.inbound.has_mapping() || isolation.unmap_segment(&mut self.inbound).is_ok();
        outbound && inbound
    }
}

fn write_address(mapping: &mut MappedBar, offset: usize, value: u64) -> Result<(), MmioError> {
    mapping.write_u32(offset, value as u32)?;
    mapping.write_u32(offset + 4, (value >> 32) as u32)
}

#[derive(Clone, Copy, Debug)]
enum Error {
    Admission(EnableError),
    Completion,
    Isolation,
    Memory,
    Probe(ProbeError),
    Queue,
    Timeout,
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
            Self::Completion => formatter.write_str("the block completion was invalid"),
            Self::Isolation => formatter.write_str("the DMA domain refused a queue buffer"),
            Self::Memory => formatter.write_str("a queue buffer is unavailable"),
            Self::Probe(error) => write!(formatter, "{error}"),
            Self::Queue => formatter.write_str("the device refused the split queue"),
            Self::Timeout => formatter.write_str("the device did not complete the read"),
        }
    }
}
