use core::fmt;
use core::sync::atomic::{Ordering, fence};

use pci_config::EnableError;
use timebase::PollLimit;
use virtio::{Notification, Transport, block, common, split};
use wost::arch::current::pci::MappedBar;
use wost::mm::DmaSegment;
use wost::mm::pool::{self, ArenaId, FrameKind};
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
    arena: ArenaId,
) -> ReadOutcome {
    let at = device.at();
    let Some(mut queue) = BlockQueue::new(context, arena) else {
        warn!("virtio: {at} could not allocate a block request");
        return ReadOutcome::Refused;
    };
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
    let mut run = |queue: &mut BlockQueue, sectors: &[u64]| {
        transfer(
            device,
            &mut registers,
            transport.notify,
            extra.as_mut(),
            queue,
            sectors,
        )
    };
    let outcome = match run(&mut queue, &[0, 0]) {
        ReadOutcome::Read {
            all_zero,
            active_domains,
        } if queue.reset() => match run(&mut queue, &[0]) {
            ReadOutcome::Read {
                all_zero: restarted_zero,
                active_domains: restarted_domains,
            } => ReadOutcome::Read {
                all_zero: all_zero && restarted_zero,
                active_domains: active_domains.min(restarted_domains),
            },
            failure => failure,
        },
        ReadOutcome::Read { .. } => ReadOutcome::Refused,
        failure => failure,
    };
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
    queue: &mut BlockQueue,
    sectors: &[u64],
) -> ReadOutcome {
    let at = device.at();
    match iommu::establish(device) {
        iommu::EstablishOutcome::Established => {}
        iommu::EstablishOutcome::Unavailable => return ReadOutcome::Refused,
        iommu::EstablishOutcome::Quarantined => return ReadOutcome::Retained,
    }
    let result = queue.admit(device, registers.mapping).and_then(|()| {
        let notify_offset = queue.activate(registers, notify)?;
        let doorbell = extra.unwrap_or(&mut *registers.mapping);
        let mut all_zero = true;
        for &sector in sectors {
            all_zero &= queue.read_sector(sector, doorbell, notify_offset)?;
        }
        Ok(all_zero)
    });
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
    if fenced.is_err() {
        return ReadOutcome::Retained;
    }
    if !iommu::release_candidate(device, &mut [&mut queue.outbound, &mut queue.inbound]) {
        warn!("virtio: {at} block DMA retirement was quarantined");
        return ReadOutcome::Retained;
    }
    if reset.is_err() {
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
struct BlockQueue {
    outbound: DmaSegment,
    inbound: DmaSegment,
    completed: u16,
}

impl BlockQueue {
    fn new(context: &mut ThreadContext, arena: ArenaId) -> Option<Self> {
        let mut pages = pool::earmark(context, arena, 2).ok()?;
        let mut queue = Self {
            outbound: DmaSegment::zeroed_arena(pages.take(FrameKind::ArenaData)?)?,
            inbound: DmaSegment::zeroed_arena(pages.take(FrameKind::ArenaData)?)?,
            completed: 0,
        };
        queue.prepare().then_some(queue)
    }

    fn reset(&mut self) -> bool {
        self.completed = 0;
        self.outbound.zero() && self.inbound.zero() && self.prepare()
    }

    fn prepare(&mut self) -> bool {
        let (Some(out), Some(input)) = (self.outbound.address(), self.inbound.address()) else {
            return false;
        };
        let header = split::descriptor(
            out.get() + REQUEST as u64,
            block::REQUEST_BYTES,
            false,
            Some(1),
        );
        let data = split::descriptor(
            input.get() + DATA as u64,
            block::SECTOR_BYTES,
            true,
            Some(2),
        );
        let status = split::descriptor(input.get() + STATUS as u64, 1, true, None);
        self.outbound.write_at(0, &header)
            && self.outbound.write_at(split::DESCRIPTOR_BYTES, &data)
            && self.outbound.write_at(2 * split::DESCRIPTOR_BYTES, &status)
            && self.outbound.write_u16_at(AVAILABLE, split::NO_INTERRUPT)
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

    fn activate(&self, registers: &mut Common<'_>, notify: Notification) -> Result<usize, Error> {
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
        Ok(queue.notify_offset)
    }

    fn read_sector(
        &mut self,
        sector: u64,
        doorbell: &mut MappedBar,
        notify_offset: usize,
    ) -> Result<bool, Error> {
        let slot = usize::from(self.completed % QUEUE_DEPTH);
        let available = AVAILABLE + split::RING_ELEMENTS + slot * size_of::<u16>();
        if !self
            .outbound
            .write_at(REQUEST, &block::read_request(sector))
            || !self.outbound.write_u16_at(available, 0)
            || !self
                .inbound
                .write_at(DATA, &[0xa5; block::SECTOR_BYTES as usize])
            || !self.inbound.write_at(STATUS, &[u8::MAX])
        {
            return Err(Error::Memory);
        }
        fence(Ordering::Release);
        let next = self.completed.wrapping_add(1);
        if !self
            .outbound
            .write_u16_at(AVAILABLE + split::RING_INDEX, next)
        {
            return Err(Error::Memory);
        }
        fence(Ordering::SeqCst);
        doorbell.write_u16(notify_offset, 0)?;
        let all_zero = self.complete(slot, next)?;
        self.completed = next;
        Ok(all_zero)
    }

    fn complete(&self, slot: usize, next: u16) -> Result<bool, Error> {
        let mut limit = PollLimit::after_ms(clock_ns(), 500, 500_000);
        while limit.permit(clock_ns()) {
            let index = self
                .inbound
                .read_u16_at(split::RING_INDEX)
                .ok_or(Error::Memory)?;
            if index == self.completed {
                core::hint::spin_loop();
                continue;
            }
            if index != next {
                return Err(Error::Completion);
            }
            fence(Ordering::Acquire);
            let used = split::RING_ELEMENTS + slot * split::USED_ELEMENT_BYTES;
            let mut element = [0; split::USED_ELEMENT_BYTES];
            let mut status = [u8::MAX];
            let mut data = [0; block::SECTOR_BYTES as usize];
            if !self.inbound.read_at(used, &mut element)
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
