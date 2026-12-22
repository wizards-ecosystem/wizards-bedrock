use pci_config::header;
use virtio::common;

use crate::Width;
use crate::virtio_device::{
    COMMON_OFFSET, DEVICE_BYTES, DEVICE_OFFSET, ISR_OFFSET, NOTIFY_BYTES, NOTIFY_OFFSET,
    REGISTER_BYTES,
};

// A device the guest owns takes the slot after these.
pub const SLOTS: usize = 3;

pub(crate) const INTERRUPT_LINES: [u8; SLOTS + 1] = [5, 10, 11, 12];

const HOST_BRIDGE: u32 = 0x0008_1b36;
const HOST_BRIDGE_CLASS: u32 = 0x0600_0000;
const VIRTIO_VENDOR: u32 = 0x1af4;
const VIRTIO_DEVICE_BASE: u32 = 0x1040;
const FIRST_WINDOW: u32 = 0xc000;
const WINDOW_STRIDE: u32 = 0x400;
const PORT_WINDOW: u32 = 1;
const CAPABILITY_LIST: u32 = 1 << 20;
pub(crate) const INTERRUPT_STATUS: u32 = 1 << 19;
pub(crate) const INTERRUPT_PIN_A: u32 = 1 << 8;

pub(crate) const SUBSYSTEM: u16 = 0x2c;
const CAPABILITIES: u16 = 0x34;
pub(crate) const INTERRUPT: u16 = 0x3c;
const FIRST_CAPABILITY: u16 = 0x40;
const CAPABILITY_STRIDE: u16 = 20;
const VENDOR_CAPABILITY: u32 = 0x09;

pub(crate) mod command {
    pub(super) const PORT_SPACE: u16 = 1;
    pub(crate) const MEMORY_SPACE: u16 = 1 << 1;
    pub(crate) const BUS_MASTER: u16 = 1 << 2;
    pub(crate) const INTERRUPT_DISABLE: u16 = 1 << 10;
    pub(super) const WRITABLE: u16 = PORT_SPACE | BUS_MASTER | INTERRUPT_DISABLE;
}

const REGIONS: [(u32, u32, u32); 4] = [
    (1, COMMON_OFFSET as u32, common::BYTES),
    (2, NOTIFY_OFFSET as u32, NOTIFY_BYTES as u32),
    (3, ISR_OFFSET as u32, 1),
    (4, DEVICE_OFFSET as u32, DEVICE_BYTES as u32),
];

pub(crate) fn host_bridge(register: u16) -> u32 {
    match register {
        header::VENDOR => HOST_BRIDGE,
        header::CLASS => HOST_BRIDGE_CLASS,
        _ => 0,
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Identity {
    pub(crate) virtio_type: u32,
    pub(crate) class: u32,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Configuration {
    command: u16,
    window: u32,
    line: u8,
}

impl Configuration {
    pub(crate) fn new(slot: usize) -> Self {
        Self {
            command: command::PORT_SPACE,
            window: FIRST_WINDOW + slot as u32 * WINDOW_STRIDE,
            line: INTERRUPT_LINES.get(slot).copied().unwrap_or(0),
        }
    }

    pub(crate) fn interrupts_enabled(self) -> bool {
        self.command & command::INTERRUPT_DISABLE == 0
    }

    pub(crate) fn offset_of(self, port: u16, width: Width) -> Option<u8> {
        let offset = u32::from(port).checked_sub(self.window)?;
        (self.command & command::PORT_SPACE != 0
            && offset + u32::from(width.bytes()) <= REGISTER_BYTES)
            .then_some(offset as u8)
    }

    pub(crate) fn read(self, identity: Identity, register: u16, interrupt: bool) -> u32 {
        let device = VIRTIO_DEVICE_BASE + identity.virtio_type;
        match register {
            header::VENDOR | SUBSYSTEM => device << 16 | VIRTIO_VENDOR,
            header::COMMAND => {
                let status = if interrupt { INTERRUPT_STATUS } else { 0 };
                CAPABILITY_LIST | status | u32::from(self.command)
            }
            header::CLASS => identity.class << 8 | 1,
            header::BAR0 => self.window | PORT_WINDOW,
            CAPABILITIES => u32::from(FIRST_CAPABILITY),
            INTERRUPT => INTERRUPT_PIN_A | u32::from(self.line),
            _ => capability(register),
        }
    }

    pub(crate) fn write(&mut self, register: u16, value: u32) {
        match register {
            header::COMMAND => self.command = value as u16 & command::WRITABLE,
            header::BAR0 => self.window = value & !(REGISTER_BYTES - 1),
            INTERRUPT => self.line = value as u8,
            _ => {}
        }
    }
}

fn capability(register: u16) -> u32 {
    let Some(at) = register.checked_sub(FIRST_CAPABILITY) else {
        return 0;
    };
    let index = at / CAPABILITY_STRIDE;
    let Some(&(kind, offset, bytes)) = REGIONS.get(usize::from(index)) else {
        return 0;
    };
    match at % CAPABILITY_STRIDE {
        0 => {
            let next = if usize::from(index) + 1 < REGIONS.len() {
                register + CAPABILITY_STRIDE
            } else {
                0
            };
            kind << 24
                | u32::from(CAPABILITY_STRIDE) << 16
                | u32::from(next) << 8
                | VENDOR_CAPABILITY
        }
        8 => offset,
        12 => bytes,
        // Word 4 names BAR 0. Word 16 of the notify capability is a zero multiplier, so every
        // queue notifies through one port.
        _ => 0,
    }
}
