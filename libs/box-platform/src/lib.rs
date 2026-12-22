#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

use core::fmt;

#[cfg_attr(verus_only, verifier::external)]
mod acpi;
#[cfg_attr(verus_only, verifier::external)]
mod aml;
mod buffers;
#[cfg_attr(verus_only, verifier::external)]
mod cmos;
pub mod frame;
#[cfg_attr(verus_only, verifier::external)]
mod pci;
#[cfg_attr(verus_only, verifier::external)]
mod pic;
#[cfg_attr(verus_only, verifier::external)]
mod pit;
mod queue;
mod request;
#[cfg_attr(verus_only, verifier::external)]
mod tables;
#[cfg_attr(verus_only, verifier::external)]
mod time;
#[cfg_attr(verus_only, verifier::external)]
mod uart;
#[cfg_attr(verus_only, verifier::external)]
mod virtio_device;

pub use buffers::{Buffers, MAX_SEGMENTS, Segment};
pub use pci::SLOTS;
pub use request::{BlockAccess, BlockOperation, IDENTITY_BYTES};
pub use tables::{
    ACPI_TABLE_BYTES, ACPI_TABLES, GENERATION_ID, GENERATION_ID_BYTES, write_acpi_tables,
};
pub use virtio_device::{Device, Outcome, RECEIVE_QUEUE, Request, TRANSMIT_QUEUE, Token, Work};

use acpi::PowerRegisters;
use cmos::Clock;
use pci::INTERRUPT_LINES;
use pic::{Chip, InterruptController};
use pit::Timer;
use uart::Uart;
use virtio_device::VirtioDevice;
use vstd::prelude::verus_verify;
#[cfg(verus_only)]
use vstd::prelude::*;

pub(crate) const RESET_PORT: u16 = 0xcf9;
pub(crate) const RESET_FULL: u8 = 0x06;
pub(crate) const SYSTEM_CONTROL_INTERRUPT: u8 = 9;

const TIMER_INTERRUPT: u8 = 0;
const SERIAL_INTERRUPT: u8 = 4;
const CONFIGURATION_ADDRESS: u16 = 0xcf8;
const CONFIGURATION_DATA: u16 = 0xcfc;
const CONFIGURATION_DATA_LAST: u16 = 0xcff;

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fault;

#[cfg_attr(verus_only, verifier::external)]
impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the range is outside guest memory or the request")
    }
}

#[cfg_attr(verus_only, verifier::external)]
impl core::error::Error for Fault {}

#[verus_verify]
pub trait GuestMemory {
    fn read(&self, address: u64, into: &mut [u8]) -> Result<(), Fault>;
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Fault>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Width {
    Byte,
    Word,
    Long,
}

impl Width {
    pub const fn from_bytes(bytes: u8) -> Option<Self> {
        match bytes {
            1 => Some(Self::Byte),
            2 => Some(Self::Word),
            4 => Some(Self::Long),
            _ => None,
        }
    }

    pub const fn bytes(self) -> u8 {
        match self {
            Self::Byte => 1,
            Self::Word => 2,
            Self::Long => 4,
        }
    }

    pub(crate) const fn open_bus(self) -> u32 {
        u32::MAX >> (32 - 8 * self.bytes() as u32)
    }
}

#[must_use]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Effect {
    Nothing,
    QueueNotified { device: usize, queue: u16 },
    PowerOff,
    Reset,
}

#[derive(Clone, Copy, Debug)]
enum Fixed {
    InterruptCommand(Chip),
    InterruptData(Chip),
    InterruptTrigger(Chip),
    Timer(u8),
    SystemControl,
    KeyboardCommand,
    ClockIndex,
    ClockData,
    Serial(u8),
    Power(u8),
    Configuration,
}

impl Fixed {
    fn at(port: u16) -> Option<Self> {
        const POWER_LAST: u16 = acpi::BASE + acpi::BYTES - 1;

        Some(match port {
            0x20 => Self::InterruptCommand(Chip::Master),
            0x21 => Self::InterruptData(Chip::Master),
            0xa0 => Self::InterruptCommand(Chip::Slave),
            0xa1 => Self::InterruptData(Chip::Slave),
            0x4d0 => Self::InterruptTrigger(Chip::Master),
            0x4d1 => Self::InterruptTrigger(Chip::Slave),
            0x40..=0x43 => Self::Timer((port - 0x40) as u8),
            0x61 => Self::SystemControl,
            0x64 => Self::KeyboardCommand,
            0x70 => Self::ClockIndex,
            0x71 => Self::ClockData,
            0x3f8..=0x3ff => Self::Serial((port - 0x3f8) as u8),
            acpi::BASE..=POWER_LAST => Self::Power((port - acpi::BASE) as u8),
            CONFIGURATION_ADDRESS..=CONFIGURATION_DATA_LAST => Self::Configuration,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Platform {
    interrupts: InterruptController,
    timer: Timer,
    // When the tick the guest is serving came.
    tick: Option<u64>,
    resting_until: u64,
    serial: Uart,
    clock: Clock,
    power: PowerRegisters,
    configuration_address: u32,
    devices: [Option<VirtioDevice>; SLOTS],
}

impl Platform {
    pub fn new(devices: [Option<Device>; SLOTS], wall_seconds: u64, now_ns: u64) -> Self {
        let level_lines = INTERRUPT_LINES
            .iter()
            .fold(1 << SYSTEM_CONTROL_INTERRUPT, |lines, line| {
                lines | 1 << line
            });
        let mut slots = [None; SLOTS];
        for (slot, (function, device)) in slots.iter_mut().zip(devices).enumerate() {
            *function = device.map(|device| VirtioDevice::new(slot, device));
        }
        Self {
            interrupts: InterruptController::new(level_lines),
            timer: Timer::new(),
            tick: None,
            resting_until: 0,
            serial: Uart::new(),
            clock: Clock::new(wall_seconds, now_ns),
            power: PowerRegisters::new(),
            configuration_address: 0,
            devices: slots,
        }
    }

    // After a tick the guest has as long to itself as it took to serve that tick, so one whose
    // handler takes longer than the period still runs.
    pub fn advance(&mut self, now_ns: u64) {
        if self.interrupts.is_busy(TIMER_INTERRUPT) {
            return;
        }
        if now_ns >= self.resting_until && self.timer.expire(now_ns) {
            self.interrupts.pulse(TIMER_INTERRUPT);
            self.tick = Some(now_ns);
        }
    }

    pub fn next_deadline(&self) -> Option<u64> {
        if self.interrupts.is_busy(TIMER_INTERRUPT) {
            return None;
        }
        self.timer.deadline().map(|due| due.max(self.resting_until))
    }

    pub fn interrupt_pending(&self) -> bool {
        self.interrupts.pending()
    }

    pub fn acknowledge_interrupt(&mut self) -> Option<u8> {
        self.interrupts.acknowledge()
    }

    pub fn read_port(&mut self, port: u16, width: Width, now_ns: u64) -> u32 {
        self.advance(now_ns);
        let value = if let Some(offset) = configuration_offset(port, width) {
            self.read_configuration() >> (8 * offset) & width.open_bus()
        } else if port == CONFIGURATION_ADDRESS && width == Width::Long {
            self.configuration_address
        } else if let Some((device, offset)) = self.device_at(port, width) {
            device.read(offset, width)
        } else {
            (0..width.bytes()).rev().fold(0, |value, index| {
                let byte = port
                    .checked_add(u16::from(index))
                    .and_then(Fixed::at)
                    .map_or(u8::MAX, |fixed| self.read_fixed(fixed, now_ns));
                value << 8 | u32::from(byte)
            })
        };
        self.route_interrupts();
        value
    }

    pub fn write_port(&mut self, port: u16, width: Width, value: u32, now_ns: u64) -> Effect {
        self.advance(now_ns);
        let effect = if let Some(offset) = configuration_offset(port, width) {
            let mask = width.open_bus() << (8 * offset);
            let merged = self.read_configuration() & !mask | value << (8 * offset) & mask;
            self.write_configuration(merged);
            Effect::Nothing
        } else if port == CONFIGURATION_ADDRESS && width == Width::Long {
            self.configuration_address = value;
            Effect::Nothing
        } else if port == RESET_PORT && width == Width::Byte {
            const RESET_PROCESSOR: u32 = 1 << 2;
            if value & RESET_PROCESSOR != 0 {
                Effect::Reset
            } else {
                Effect::Nothing
            }
        } else if let Some((device, offset)) = self.device_at(port, width) {
            device.write(offset, width, value)
        } else {
            let mut effect = Effect::Nothing;
            for (index, byte) in (0..width.bytes()).zip(value.to_le_bytes()) {
                let fixed = port.checked_add(u16::from(index)).and_then(Fixed::at);
                if let Some(fixed) = fixed {
                    let raised = self.write_fixed(fixed, byte, now_ns);
                    if raised != Effect::Nothing {
                        effect = raised;
                    }
                }
            }
            effect
        };
        if !self.interrupts.is_busy(TIMER_INTERRUPT)
            && let Some(tick) = self.tick.take()
        {
            self.resting_until = now_ns.saturating_add(now_ns.saturating_sub(tick));
        }
        self.route_interrupts();
        effect
    }

    pub fn drain_serial(&mut self, into: &mut [u8]) -> usize {
        let drained = self.serial.drain(into);
        self.route_interrupts();
        drained
    }

    pub fn feed_serial(&mut self, bytes: &[u8]) -> usize {
        let accepted = self.serial.feed(bytes);
        self.route_interrupts();
        accepted
    }

    pub fn next_request(
        &mut self,
        memory: &mut impl GuestMemory,
        device: usize,
        queue: u16,
    ) -> Option<Request> {
        let request = self
            .devices
            .get_mut(device)?
            .as_mut()?
            .next_request(memory, queue);
        self.route_interrupts();
        request
    }

    pub fn finish(&mut self, memory: &mut impl GuestMemory, token: Token, outcome: Outcome) {
        if let Some(Some(device)) = self.devices.get_mut(token.slot()) {
            device.finish(memory, token, outcome);
        }
        self.route_interrupts();
    }

    pub fn change_generation(
        &mut self,
        memory: &mut impl GuestMemory,
        generation: [u8; GENERATION_ID_BYTES],
    ) -> Result<(), Fault> {
        memory.write(GENERATION_ID, &generation)?;
        self.power.raise_generation_change();
        self.route_interrupts();
        Ok(())
    }

    fn route_interrupts(&mut self) {
        self.interrupts
            .set_line(SERIAL_INTERRUPT, self.serial.interrupt());
        self.interrupts
            .set_line(SYSTEM_CONTROL_INTERRUPT, self.power.interrupt());
        for (device, line) in self.devices.iter().zip(INTERRUPT_LINES) {
            if let Some(device) = device {
                self.interrupts.set_line(line, device.interrupt());
            }
        }
    }

    // A guest may move a window over a fixed port; the fixed port then answers.
    fn device_at(&mut self, port: u16, width: Width) -> Option<(&mut VirtioDevice, u8)> {
        let last = port.checked_add(u16::from(width.bytes()) - 1)?;
        if (port..=last).any(|port| Fixed::at(port).is_some()) {
            return None;
        }
        self.devices.iter_mut().flatten().find_map(|device| {
            let offset = device.configuration.offset_of(port, width)?;
            Some((device, offset))
        })
    }

    fn read_fixed(&mut self, fixed: Fixed, now_ns: u64) -> u8 {
        match fixed {
            Fixed::InterruptCommand(chip) => self.interrupts.read_command(chip),
            Fixed::InterruptData(chip) => self.interrupts.read_mask(chip),
            Fixed::InterruptTrigger(chip) => self.interrupts.read_trigger(chip),
            Fixed::Timer(register) => self.timer.read(register, now_ns),
            Fixed::SystemControl => self.timer.read_system(now_ns),
            Fixed::ClockData => self.clock.read(now_ns),
            Fixed::Serial(register) => self.serial.read(register),
            Fixed::Power(offset) => self.power.read(offset, now_ns),
            Fixed::KeyboardCommand | Fixed::ClockIndex | Fixed::Configuration => u8::MAX,
        }
    }

    fn write_fixed(&mut self, fixed: Fixed, value: u8, now_ns: u64) -> Effect {
        const PULSE_RESET: u8 = 0xfe;

        match fixed {
            Fixed::InterruptCommand(chip) => self.interrupts.write_command(chip, value),
            Fixed::InterruptData(chip) => self.interrupts.write_data(chip, value),
            Fixed::InterruptTrigger(chip) => self.interrupts.write_trigger(chip, value),
            Fixed::Timer(register) => self.timer.write(register, value, now_ns),
            Fixed::SystemControl => self.timer.write_system(value, now_ns),
            Fixed::KeyboardCommand if value == PULSE_RESET => return Effect::Reset,
            Fixed::ClockIndex => self.clock.select(value),
            Fixed::Serial(register) => self.serial.write(register, value),
            Fixed::Power(offset) => {
                if self.power.write(offset, value) {
                    return Effect::PowerOff;
                }
            }
            Fixed::KeyboardCommand | Fixed::ClockData | Fixed::Configuration => {}
        }
        Effect::Nothing
    }

    fn selected(&self) -> Option<(u8, u16)> {
        const ENABLE: u32 = 1 << 31;
        const BUS: u32 = 0xff << 16;
        const FUNCTION: u32 = 0b111 << 8;

        let address = self.configuration_address;
        (address & (ENABLE | BUS | FUNCTION) == ENABLE)
            .then_some(((address >> 11 & 0x1f) as u8, (address & 0xfc) as u16))
    }

    fn read_configuration(&self) -> u32 {
        let Some((device, register)) = self.selected() else {
            return u32::MAX;
        };
        let Some(slot) = device.checked_sub(1) else {
            return pci::host_bridge(register);
        };
        match self.devices.get(usize::from(slot)) {
            Some(Some(device)) => device.read_configuration(register),
            _ => u32::MAX,
        }
    }

    fn write_configuration(&mut self, value: u32) {
        let Some((device, register)) = self.selected() else {
            return;
        };
        let slot = usize::from(device).wrapping_sub(1);
        if let Some(Some(device)) = self.devices.get_mut(slot) {
            device.configuration.write(register, value);
        }
    }
}

fn configuration_offset(port: u16, width: Width) -> Option<u32> {
    let offset = port.checked_sub(CONFIGURATION_DATA)?;
    (offset + u16::from(width.bytes()) <= 4).then_some(u32::from(offset))
}

#[cfg(test)]
mod tests;
