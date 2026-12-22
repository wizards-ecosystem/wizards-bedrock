use crate::time::ticks;

pub(crate) const BASE: u16 = 0x600;
pub(crate) const BYTES: u16 = 0x10;
pub(crate) const EVENT: u16 = BASE;
pub(crate) const CONTROL: u16 = BASE + 4;
pub(crate) const TIMER: u16 = BASE + 8;
pub(crate) const GENERAL: u16 = BASE + 12;
pub(crate) const EVENT_BYTES: u8 = 4;
pub(crate) const CONTROL_BYTES: u8 = 2;
pub(crate) const TIMER_BYTES: u8 = 4;
pub(crate) const GENERAL_BYTES: u8 = 2;
pub(crate) const SOFT_OFF: u8 = 5;

const TIMER_HERTZ: u32 = 3_579_545;
const TIMER_MASK: u64 = (1 << 24) - 1;
const ACPI_ENABLED: u8 = 1;
const GENERATION_CHANGED: u8 = 1;

mod offset {
    pub(super) const EVENT_STATUS: u8 = 0;
    pub(super) const EVENT_STATUS_HIGH: u8 = 1;
    pub(super) const EVENT_ENABLE: u8 = 2;
    pub(super) const EVENT_ENABLE_HIGH: u8 = 3;
    pub(super) const CONTROL: u8 = 4;
    pub(super) const CONTROL_HIGH: u8 = 5;
    pub(super) const TIMER: u8 = 8;
    pub(super) const TIMER_LAST: u8 = 11;
    pub(super) const GENERAL_STATUS: u8 = 12;
    pub(super) const GENERAL_ENABLE: u8 = 13;
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct PowerRegisters {
    event_enable: [u8; 2],
    general_status: u8,
    general_enable: u8,
}

impl PowerRegisters {
    pub(crate) const fn new() -> Self {
        Self {
            event_enable: [0; 2],
            general_status: 0,
            general_enable: 0,
        }
    }

    pub(crate) fn interrupt(self) -> bool {
        self.general_status & self.general_enable != 0
    }

    pub(crate) fn raise_generation_change(&mut self) {
        self.general_status |= GENERATION_CHANGED;
    }

    pub(crate) fn read(self, offset: u8, now: u64) -> u8 {
        match offset {
            offset::EVENT_STATUS | offset::EVENT_STATUS_HIGH | offset::CONTROL_HIGH => 0,
            offset::EVENT_ENABLE => self.event_enable[0],
            offset::EVENT_ENABLE_HIGH => self.event_enable[1],
            offset::CONTROL => ACPI_ENABLED,
            offset::TIMER..=offset::TIMER_LAST => {
                let timer = ticks(now, TIMER_HERTZ) & TIMER_MASK;
                (timer >> (8 * (offset - offset::TIMER))) as u8
            }
            offset::GENERAL_STATUS => self.general_status,
            offset::GENERAL_ENABLE => self.general_enable,
            _ => u8::MAX,
        }
    }

    #[must_use]
    pub(crate) fn write(&mut self, offset: u8, value: u8) -> bool {
        const SLEEP: u8 = 1 << 5;

        match offset {
            offset::EVENT_ENABLE => self.event_enable[0] = value,
            offset::EVENT_ENABLE_HIGH => self.event_enable[1] = value,
            offset::CONTROL_HIGH => {
                return value & SLEEP != 0 && value >> 2 & 0b111 == SOFT_OFF;
            }
            offset::GENERAL_STATUS => self.general_status &= !value,
            offset::GENERAL_ENABLE => self.general_enable = value,
            _ => {}
        }
        false
    }
}
