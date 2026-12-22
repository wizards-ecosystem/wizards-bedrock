use virtio::block::{FLUSH, READ_ONLY, REQUEST_BYTES, SECTOR_BYTES, STATUS_OK};
use virtio::common;
use virtio::net::{MAX_FRAME, MIN_FRAME};
use virtio_queue::HEADER_BYTES;

use crate::buffers::{Buffers, MAX_SEGMENTS};
use crate::pci::{Configuration, Identity};
use crate::queue::{Broken, Chain, QUEUE_SIZE, Queue};
use crate::{Effect, GuestMemory, Width};

pub(crate) const REGISTER_BYTES: u32 = 256;
pub(crate) const COMMON_OFFSET: u8 = 0;
pub(crate) const NOTIFY_OFFSET: u8 = 0x40;
pub(crate) const NOTIFY_BYTES: u8 = 4;
pub(crate) const ISR_OFFSET: u8 = 0x44;
pub(crate) const DEVICE_OFFSET: u8 = 0x80;
pub(crate) const DEVICE_BYTES: u8 = 0x40;

pub const RECEIVE_QUEUE: u16 = 0;
pub const TRANSMIT_QUEUE: u16 = 1;
pub const IDENTITY_BYTES: usize = 20;

const MAX_QUEUES: usize = 2;
const INDIRECT_DESCRIPTORS: u64 = 1 << 28;
const FRAME_HEADER_BYTES: u32 = HEADER_BYTES as u32;

mod isr {
    pub(super) const QUEUE: u8 = 1;
    pub(super) const CONFIGURATION: u8 = 1 << 1;
}

mod block {
    pub(super) const SEGMENT_LIMIT: u64 = 1 << 2;
    pub(super) const READ: u32 = 0;
    pub(super) const WRITE: u32 = 1;
    pub(super) const FLUSH: u32 = 4;
    pub(super) const IDENTIFY: u32 = 8;
    pub(super) const STATUS_ERROR: u8 = 1;
    pub(super) const STATUS_UNSUPPORTED: u8 = 2;
}

const NETWORK_ADDRESS: u64 = 1 << 5;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockAccess {
    ReadOnly,
    ReadWrite,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Device {
    Block { sectors: u64, access: BlockAccess },
    Network { address: [u8; 6] },
    Entropy,
}

impl Device {
    fn identity(self) -> Identity {
        let (virtio_type, class) = match self {
            Self::Network { .. } => (1, 0x02_0000),
            Self::Block { .. } => (2, 0x01_8000),
            Self::Entropy => (4, 0xff_0000),
        };
        Identity { virtio_type, class }
    }

    fn queues(self) -> u16 {
        match self {
            Self::Network { .. } => 2,
            Self::Block { .. } | Self::Entropy => 1,
        }
    }

    fn features(self) -> u64 {
        common::VERSION_1
            | INDIRECT_DESCRIPTORS
            | match self {
                Self::Block { access, .. } => {
                    let read_only = match access {
                        BlockAccess::ReadOnly => READ_ONLY,
                        BlockAccess::ReadWrite => 0,
                    };
                    FLUSH | block::SEGMENT_LIMIT | read_only
                }
                Self::Network { .. } => NETWORK_ADDRESS,
                Self::Entropy => 0,
            }
    }

    fn configuration(self) -> [u8; DEVICE_BYTES as usize] {
        let mut bytes = [0; DEVICE_BYTES as usize];
        match self {
            Self::Block { sectors, .. } => {
                bytes[..8].copy_from_slice(&sectors.to_le_bytes());
                bytes[12..16].copy_from_slice(&(MAX_SEGMENTS as u32 - 2).to_le_bytes());
            }
            Self::Network { address } => bytes[..6].copy_from_slice(&address),
            Self::Entropy => {}
        }
        bytes
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Token {
    device: u8,
    queue: u16,
    head: u16,
    epoch: u32,
    prefix: u32,
    capacity: u32,
    status: Option<u64>,
}

impl Token {
    pub(crate) fn slot(&self) -> usize {
        usize::from(self.device)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockOperation {
    Read { sector: u64, sectors: u32 },
    Write { sector: u64, sectors: u32 },
    Flush,
    Identify,
}

#[derive(Clone, Copy, Debug)]
pub enum Work {
    Block(BlockOperation),
    Transmit,
    Receive,
    Entropy,
}

#[derive(Clone, Copy, Debug)]
pub struct Request {
    pub token: Token,
    pub work: Work,
    pub data: Buffers,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Done { written: u32 },
    Failed,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct VirtioDevice {
    slot: u8,
    device: Device,
    pub(crate) configuration: Configuration,
    isr: u8,
    status: u8,
    device_feature_select: u32,
    driver_feature_select: u32,
    driver_features: u64,
    queue_select: u16,
    queues: [Queue; MAX_QUEUES],
    epoch: u32,
}

impl VirtioDevice {
    pub(crate) fn new(slot: usize, device: Device) -> Self {
        Self {
            slot: slot as u8,
            device,
            configuration: Configuration::new(slot),
            isr: 0,
            status: 0,
            device_feature_select: 0,
            driver_feature_select: 0,
            driver_features: 0,
            queue_select: 0,
            queues: [Queue::RESET; MAX_QUEUES],
            epoch: 0,
        }
    }

    fn reset(&mut self) {
        *self = Self {
            configuration: self.configuration,
            epoch: self.epoch.wrapping_add(1),
            ..Self::new(usize::from(self.slot), self.device)
        };
    }

    pub(crate) fn interrupt(&self) -> bool {
        self.isr != 0 && self.configuration.interrupts_enabled()
    }

    pub(crate) fn read_configuration(&self, register: u16) -> u32 {
        self.configuration
            .read(self.device.identity(), register, self.isr != 0)
    }

    fn running(&self) -> bool {
        self.status & (common::DRIVER_OK | common::NEEDS_RESET) == common::DRIVER_OK
    }

    fn fail(&mut self) {
        if self.status & common::DRIVER_OK != 0 {
            self.isr |= isr::CONFIGURATION;
        }
        self.status |= common::NEEDS_RESET;
    }

    fn queue_mut(&mut self, index: u16) -> Option<&mut Queue> {
        self.queues
            .get_mut(..usize::from(self.device.queues()))?
            .get_mut(usize::from(index))
    }

    pub(crate) fn read(&mut self, offset: u8, width: Width) -> u32 {
        const DEVICE_END: u8 = DEVICE_OFFSET + DEVICE_BYTES;

        let shift = 8 * u32::from(offset % 4);
        if u32::from(offset % 4) + u32::from(width.bytes()) > 4 {
            return width.open_bus();
        }
        let word = match offset {
            ISR_OFFSET => {
                let isr = self.isr;
                self.isr = 0;
                u32::from(isr)
            }
            DEVICE_OFFSET..DEVICE_END => {
                let at = usize::from((offset - DEVICE_OFFSET) & !3);
                self.device
                    .configuration()
                    .get(at..)
                    .and_then(|bytes| bytes.first_chunk())
                    .map_or(0, |bytes| u32::from_le_bytes(*bytes))
            }
            _ if u32::from(offset) < common::BYTES => self.read_common(usize::from(offset & !3)),
            _ => 0,
        };
        word >> shift & width.open_bus()
    }

    fn read_common(&self, register: usize) -> u32 {
        const MSIX_AND_QUEUES: usize = common::CONFIG_MSIX_VECTOR;
        const STATUS_AND_SELECT: usize = common::DEVICE_STATUS;
        const SIZE_AND_VECTOR: usize = common::QUEUE_SIZE;
        const DESCRIPTORS_HIGH: usize = common::QUEUE_DESCRIPTORS + 4;
        const AVAILABLE_HIGH: usize = common::QUEUE_AVAILABLE + 4;
        const USED_HIGH: usize = common::QUEUE_USED + 4;

        let pair = |low: u16, high: u16| u32::from(low) | u32::from(high) << 16;
        let half = |value: u64, select: u32| match select {
            0 => value as u32,
            1 => (value >> 32) as u32,
            _ => 0,
        };
        let present = self.queue_select < self.device.queues();
        let queue = self
            .queues
            .get(usize::from(self.queue_select))
            .filter(|_| present);
        let address = |of: fn(&Queue) -> u64, select| queue.map_or(0, |q| half(of(q), select));
        match register {
            common::DEVICE_FEATURE_SELECT => self.device_feature_select,
            common::DEVICE_FEATURE => half(self.device.features(), self.device_feature_select),
            common::DRIVER_FEATURE_SELECT => self.driver_feature_select,
            common::DRIVER_FEATURE => half(self.driver_features, self.driver_feature_select),
            MSIX_AND_QUEUES => pair(common::NO_VECTOR, self.device.queues()),
            STATUS_AND_SELECT => pair(u16::from(self.status), self.queue_select),
            SIZE_AND_VECTOR => pair(queue.map_or(0, |q| q.size), common::NO_VECTOR),
            common::QUEUE_ENABLE => queue.map_or(0, |q| u32::from(q.enabled)),
            common::QUEUE_DESCRIPTORS => address(|q| q.descriptors, 0),
            DESCRIPTORS_HIGH => address(|q| q.descriptors, 1),
            common::QUEUE_AVAILABLE => address(|q| q.available, 0),
            AVAILABLE_HIGH => address(|q| q.available, 1),
            common::QUEUE_USED => address(|q| q.used, 0),
            USED_HIGH => address(|q| q.used, 1),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, offset: u8, width: Width, value: u32) -> Effect {
        if offset == NOTIFY_OFFSET && width == Width::Word {
            let queue = value as u16;
            let running = self.running();
            if running && self.queue_mut(queue).is_some_and(|queue| queue.enabled) {
                return Effect::QueueNotified {
                    device: usize::from(self.slot),
                    queue,
                };
            }
        } else if u32::from(offset) < common::BYTES {
            self.write_common(usize::from(offset), width, value);
        }
        Effect::Nothing
    }

    fn write_common(&mut self, register: usize, width: Width, value: u32) {
        match (register, width) {
            (common::DEVICE_FEATURE_SELECT, Width::Long) => self.device_feature_select = value,
            (common::DRIVER_FEATURE_SELECT, Width::Long) => self.driver_feature_select = value,
            (common::DRIVER_FEATURE, Width::Long) => {
                if self.status & common::FEATURES_OK == 0 {
                    replace_half(&mut self.driver_features, self.driver_feature_select, value);
                }
            }
            (common::DEVICE_STATUS, Width::Byte) => self.write_status(value as u8),
            (common::QUEUE_SELECT, Width::Word) => self.queue_select = value as u16,
            _ => self.write_queue(register, width, value),
        }
    }

    fn write_status(&mut self, value: u8) {
        if value == 0 {
            self.reset();
            return;
        }
        let mut accepted = value & !common::NEEDS_RESET;
        let refused = self.driver_features & !self.device.features();
        if refused != 0 || self.driver_features & common::VERSION_1 == 0 {
            accepted &= !common::FEATURES_OK;
        }
        if (self.status | accepted) & common::FEATURES_OK == 0 {
            accepted &= !common::DRIVER_OK;
        }
        self.status |= accepted;
    }

    fn write_queue(&mut self, register: usize, width: Width, value: u32) {
        let negotiated = self.status & common::FEATURES_OK != 0;
        let Some(queue) = self
            .queue_mut(self.queue_select)
            .filter(|queue| !queue.enabled)
        else {
            return;
        };
        let (address, base) = match register {
            common::QUEUE_SIZE => {
                if width == Width::Word && value.is_power_of_two() && value <= u32::from(QUEUE_SIZE)
                {
                    queue.size = value as u16;
                }
                return;
            }
            common::QUEUE_ENABLE => {
                if width == Width::Word && value == 1 && negotiated && queue.enable().is_err() {
                    self.fail();
                }
                return;
            }
            common::QUEUE_DESCRIPTORS..common::QUEUE_AVAILABLE => {
                (&mut queue.descriptors, common::QUEUE_DESCRIPTORS)
            }
            common::QUEUE_AVAILABLE..common::QUEUE_USED => {
                (&mut queue.available, common::QUEUE_AVAILABLE)
            }
            _ if register >= common::QUEUE_USED => (&mut queue.used, common::QUEUE_USED),
            _ => return,
        };
        if width == Width::Long && register.is_multiple_of(4) {
            replace_half(address, (register - base) as u32 / 4, value);
        }
    }

    // A request the device can answer alone is finished here, so each pass consumes one entry.
    pub(crate) fn next_request(
        &mut self,
        memory: &mut impl GuestMemory,
        queue: u16,
    ) -> Option<Request> {
        for _ in 0..QUEUE_SIZE {
            if !self.running() {
                return None;
            }
            let chain = match self
                .queue_mut(queue)
                .filter(|queue| queue.enabled)?
                .take(memory)
            {
                Ok(chain) => chain?,
                Err(Broken) => {
                    self.fail();
                    return None;
                }
            };
            match self.interpret(memory, queue, chain) {
                Ok((token, Ok((work, data)))) => return Some(Request { token, work, data }),
                Ok((token, Err(status))) => self.settle(memory, token, 0, status),
                Err(Broken) => {
                    self.fail();
                    return None;
                }
            }
        }
        None
    }

    fn interpret(
        &self,
        memory: &mut impl GuestMemory,
        queue: u16,
        chain: Chain,
    ) -> Result<(Token, Answer), Broken> {
        let mut token = Token {
            device: self.slot,
            queue,
            head: chain.head,
            epoch: self.epoch,
            prefix: 0,
            capacity: 0,
            status: None,
        };
        let (work, data) = match (self.device, queue) {
            (Device::Block { sectors, access }, _) => {
                let (operation, data) = match read_block(memory, chain, &mut token)? {
                    Ok(request) => request,
                    Err(status) => return Ok((token, Err(status))),
                };
                let refused = match operation {
                    BlockOperation::Read {
                        sector,
                        sectors: count,
                    } => !fits(sector, count, data.bytes(), sectors),
                    BlockOperation::Write {
                        sector,
                        sectors: count,
                    } => {
                        access == BlockAccess::ReadOnly
                            || !fits(sector, count, data.bytes(), sectors)
                    }
                    BlockOperation::Identify => data.bytes() < IDENTITY_BYTES as u32,
                    BlockOperation::Flush => false,
                };
                if refused {
                    return Ok((token, Err(block::STATUS_ERROR)));
                }
                if matches!(
                    operation,
                    BlockOperation::Read { .. } | BlockOperation::Identify
                ) {
                    token.capacity = data.bytes();
                }
                (Work::Block(operation), data)
            }
            (Device::Network { .. }, RECEIVE_QUEUE) => {
                let mut data = chain.writable;
                if data.bytes() < FRAME_HEADER_BYTES + MAX_FRAME as u32 {
                    return Err(Broken);
                }
                let mut header = [0; HEADER_BYTES];
                header[HEADER_BYTES - 2] = 1;
                data.write(memory, 0, &header)?;
                data.skip(FRAME_HEADER_BYTES);
                token.prefix = FRAME_HEADER_BYTES;
                token.capacity = data.bytes();
                (Work::Receive, data)
            }
            (Device::Network { .. }, _) => {
                let mut data = chain.readable;
                if data.bytes() < FRAME_HEADER_BYTES {
                    return Err(Broken);
                }
                data.skip(FRAME_HEADER_BYTES);
                if !(MIN_FRAME..=MAX_FRAME).contains(&(data.bytes() as usize)) {
                    return Ok((token, Err(STATUS_OK)));
                }
                (Work::Transmit, data)
            }
            (Device::Entropy, _) => {
                token.capacity = chain.writable.bytes();
                if token.capacity == 0 {
                    return Err(Broken);
                }
                (Work::Entropy, chain.writable)
            }
        };
        Ok((token, Ok((work, data))))
    }

    pub(crate) fn is_live(&self, token: &Token) -> bool {
        token.epoch == self.epoch && self.running()
    }

    pub(crate) fn finish(&mut self, memory: &mut impl GuestMemory, token: Token, outcome: Outcome) {
        let (written, status) = match outcome {
            Outcome::Done { written } => (token.prefix + written.min(token.capacity), STATUS_OK),
            Outcome::Failed => (0, block::STATUS_ERROR),
        };
        self.settle(memory, token, written, status);
    }

    fn settle(&mut self, memory: &mut impl GuestMemory, token: Token, written: u32, status: u8) {
        if !self.is_live(&token) {
            return;
        }
        let Some(queue) = self.queue_mut(token.queue) else {
            return;
        };
        let completed = match token.status {
            Some(address) => memory
                .write(address, &[status])
                .map_err(Broken::from)
                .and_then(|()| queue.finish(memory, token.head, written.saturating_add(1))),
            None => queue.finish(memory, token.head, written),
        };
        match completed {
            Ok(true) => self.isr |= isr::QUEUE,
            Ok(false) => {}
            Err(Broken) => self.fail(),
        }
    }
}

// Either work for the monitor or the status that answers the driver at once.
type Answer = Result<(Work, Buffers), u8>;

fn read_block(
    memory: &impl GuestMemory,
    chain: Chain,
    token: &mut Token,
) -> Result<Result<(BlockOperation, Buffers), u8>, Broken> {
    let Chain {
        mut readable,
        mut writable,
        ..
    } = chain;
    let mut header = [0; REQUEST_BYTES as usize];
    readable.read(memory, 0, &mut header)?;
    readable.skip(REQUEST_BYTES);
    token.status = Some(writable.pop_last_byte().ok_or(Broken)?);
    let header = u128::from_le_bytes(header);
    let sector = (header >> 64) as u64;
    Ok(match header as u32 {
        block::READ => Ok((
            BlockOperation::Read {
                sector,
                sectors: writable.bytes() / SECTOR_BYTES,
            },
            writable,
        )),
        block::WRITE => Ok((
            BlockOperation::Write {
                sector,
                sectors: readable.bytes() / SECTOR_BYTES,
            },
            readable,
        )),
        block::FLUSH => Ok((BlockOperation::Flush, Buffers::EMPTY)),
        block::IDENTIFY => Ok((BlockOperation::Identify, writable)),
        _ => Err(block::STATUS_UNSUPPORTED),
    })
}

fn fits(sector: u64, count: u32, bytes: u32, sectors: u64) -> bool {
    count > 0
        && bytes.is_multiple_of(SECTOR_BYTES)
        && sector
            .checked_add(u64::from(count))
            .is_some_and(|end| end <= sectors)
}

fn replace_half(value: &mut u64, select: u32, half: u32) {
    match select {
        0 => *value = *value & !u64::from(u32::MAX) | u64::from(half),
        1 => *value = *value & u64::from(u32::MAX) | u64::from(half) << 32,
        _ => {}
    }
}
