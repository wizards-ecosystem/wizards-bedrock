use pci_config::header;

use crate::pci::{
    INTERRUPT, INTERRUPT_LINES, INTERRUPT_PIN_A, INTERRUPT_STATUS, SUBSYSTEM, command,
};

pub(crate) const SLOT: usize = INTERRUPT_LINES.len() - 1;
pub(crate) const LINE: u8 = INTERRUPT_LINES[SLOT];

const BARS: usize = 6;
const LAST_BAR: u16 = header::BAR0 + 4 * (BARS as u16 - 1);
const TYPE_BITS: u64 = 0xf;
const WIDE: u64 = 1 << 2;
const WRITABLE: u16 = command::MEMORY_SPACE | command::BUS_MASTER | command::INTERRUPT_DISABLE;

// What a guest is told of a device it owns. Each register holds the guest address of a memory BAR
// with its type bits, beside its size; an absent BAR has no bytes.
#[derive(Clone, Copy, Debug)]
pub struct Facts {
    pub identity: u32,
    pub class: u32,
    pub subsystem: u32,
    pub bars: [(u64, u64); BARS],
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Passthrough {
    facts: Facts,
    command: u16,
    line: u8,
    bars: [u32; BARS],
    masks: [u32; BARS],
    // A message came that the guest has not taken as an interrupt.
    latched: bool,
}

impl Passthrough {
    pub(crate) fn new(facts: Facts) -> Self {
        let (mut bars, mut masks) = ([0; BARS], [0; BARS]);
        for (index, (register, bytes)) in facts.bars.into_iter().enumerate() {
            if bytes == 0 {
                continue;
            }
            let mask = !(bytes - 1) & !TYPE_BITS;
            let halves = if register & WIDE != 0 { 2 } else { 1 };
            for (half, slot) in (index..BARS).take(halves).enumerate() {
                bars[slot] = (register >> (32 * half)) as u32;
                masks[slot] = (mask >> (32 * half)) as u32;
            }
        }
        Self {
            facts,
            command: command::MEMORY_SPACE,
            line: LINE,
            bars,
            masks,
            latched: false,
        }
    }

    pub(crate) fn read(&self, register: u16) -> u32 {
        match register {
            header::VENDOR => self.facts.identity,
            header::COMMAND => {
                let status = if self.latched { INTERRUPT_STATUS } else { 0 };
                status | u32::from(self.command)
            }
            header::CLASS => self.facts.class,
            header::BAR0..=LAST_BAR => self.bars[bar(register)],
            SUBSYSTEM => self.facts.subsystem,
            INTERRUPT => INTERRUPT_PIN_A | u32::from(self.line),
            _ => 0,
        }
    }

    pub(crate) fn write(&mut self, register: u16, value: u32) {
        match register {
            header::COMMAND => self.command = value as u16 & WRITABLE,
            header::BAR0..=LAST_BAR => {
                let index = bar(register);
                let mask = self.masks[index];
                self.bars[index] = value & mask | self.bars[index] & !mask;
            }
            INTERRUPT => self.line = value as u8,
            _ => {}
        }
    }

    pub(crate) const fn latch(&mut self) {
        self.latched = true;
    }

    // Taken by the processor, so the line falls and a later message raises it again.
    pub(crate) const fn take(&mut self) {
        self.latched = false;
    }

    pub(crate) const fn interrupt(&self) -> bool {
        self.latched && self.command & command::INTERRUPT_DISABLE == 0
    }
}

const fn bar(register: u16) -> usize {
    ((register - header::BAR0) / 4) as usize
}
