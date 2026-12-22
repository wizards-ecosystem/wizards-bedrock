use crate::time::NANOSECONDS;

pub(crate) const CENTURY: u8 = 0x32;

const DAY_SECONDS: u64 = 86_400;
// 1970-01-01 counted from 0000-03-01, in the 400-year cycle of the Gregorian calendar.
const EPOCH_DAYS: u64 = 719_468;
const ERA_DAYS: u64 = 146_097;

mod register {
    pub(super) const SECONDS: u8 = 0x00;
    pub(super) const MINUTES: u8 = 0x02;
    pub(super) const HOURS: u8 = 0x04;
    pub(super) const WEEKDAY: u8 = 0x06;
    pub(super) const DAY: u8 = 0x07;
    pub(super) const MONTH: u8 = 0x08;
    pub(super) const YEAR: u8 = 0x09;
    pub(super) const STATUS_A: u8 = 0x0a;
    pub(super) const STATUS_B: u8 = 0x0b;
    pub(super) const STATUS_D: u8 = 0x0d;
}

const DIVIDER_RUNNING: u8 = 0x26;
const HOURS_24: u8 = 1 << 1;
const TIME_VALID: u8 = 1 << 7;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Clock {
    index: u8,
    wall_seconds: u64,
    origin: u64,
}

impl Clock {
    pub(crate) const fn new(wall_seconds: u64, now: u64) -> Self {
        Self {
            index: 0,
            wall_seconds,
            origin: now,
        }
    }

    pub(crate) fn select(&mut self, index: u8) {
        self.index = index & 0x7f;
    }

    pub(crate) fn read(&self, now: u64) -> u8 {
        let seconds = self
            .wall_seconds
            .saturating_add(now.saturating_sub(self.origin) / NANOSECONDS);
        let days = seconds / DAY_SECONDS;
        let (year, month, day) = civil_date(days);
        match self.index {
            register::SECONDS => decimal(seconds % 60),
            register::MINUTES => decimal(seconds / 60 % 60),
            register::HOURS => decimal(seconds / 3600 % 24),
            register::WEEKDAY => decimal((days + 4) % 7 + 1),
            register::DAY => decimal(day),
            register::MONTH => decimal(month),
            register::YEAR => decimal(year % 100),
            CENTURY => decimal(year / 100 % 100),
            register::STATUS_A => DIVIDER_RUNNING,
            register::STATUS_B => HOURS_24,
            register::STATUS_D => TIME_VALID,
            _ => 0,
        }
    }
}

const fn decimal(value: u64) -> u8 {
    (value / 10 * 16 + value % 10) as u8
}

const fn civil_date(days: u64) -> (u64, u64, u64) {
    let days = days + EPOCH_DAYS;
    let day_of_era = days % ERA_DAYS;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let (month, carry) = if shifted_month < 10 {
        (shifted_month + 3, 0)
    } else {
        (shifted_month - 9, 1)
    };
    (days / ERA_DAYS * 400 + year_of_era + carry, month, day)
}
