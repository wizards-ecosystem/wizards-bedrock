use x86_pit::{CRYSTAL_HZ, STATUS_NULL_COUNT};

use crate::time::{nanoseconds_until, ticks};

const FULL_COUNT: u32 = 1 << 16;
const REFRESH_NANOSECONDS: u64 = 15_085;
const READ_BACK: u8 = 0b11;
const OPEN_BUS: u8 = u8::MAX;

mod system {
    pub(super) const GATE: u8 = 1;
    pub(super) const SPEAKER: u8 = 1 << 1;
    pub(super) const REFRESH: u8 = 1 << 4;
    pub(super) const OUTPUT: u8 = 1 << 5;
}

#[derive(Clone, Copy, Debug)]
enum Mode {
    TerminalCount,
    Rate,
    Square,
    Strobe,
}

#[derive(Clone, Copy, Debug)]
enum Access {
    Low,
    High,
    Both,
}

#[derive(Clone, Copy, Debug)]
struct Channel {
    mode: Mode,
    access: Access,
    control: u8,
    reload: Option<u32>,
    origin: u64,
    // Ticks counted when the gate closed; the count stands still until it opens.
    held: Option<u64>,
    written_low: Option<u8>,
    read_high: bool,
    latched_count: Option<u16>,
    latched_status: Option<u8>,
}

impl Channel {
    const fn new(held: Option<u64>) -> Self {
        Self {
            mode: Mode::TerminalCount,
            access: Access::Both,
            control: 0,
            reload: None,
            origin: 0,
            held,
            written_low: None,
            read_high: false,
            latched_count: None,
            latched_status: None,
        }
    }

    fn elapsed(&self, now: u64) -> u64 {
        self.held
            .unwrap_or_else(|| ticks(now.saturating_sub(self.origin), CRYSTAL_HZ))
    }

    fn count(&self, now: u64) -> u16 {
        let Some(reload) = self.reload else { return 0 };
        let elapsed = self.elapsed(now);
        let count = match self.mode {
            Mode::TerminalCount | Mode::Strobe => u64::from(reload).wrapping_sub(elapsed),
            Mode::Rate => u64::from(reload) - elapsed % u64::from(reload),
            Mode::Square => {
                let phase = elapsed % u64::from(reload);
                let high = u64::from(reload.div_ceil(2));
                let within = if phase < high { phase } else { phase - high };
                u64::from(reload & !1).wrapping_sub(2 * within)
            }
        };
        count as u16
    }

    fn output(&self, now: u64) -> bool {
        let Some(reload) = self.reload.map(u64::from) else {
            return !matches!(self.mode, Mode::TerminalCount);
        };
        let elapsed = self.elapsed(now);
        match self.mode {
            Mode::TerminalCount => elapsed >= reload,
            Mode::Rate => elapsed % reload != reload - 1,
            Mode::Square => elapsed % reload < reload.div_ceil(2),
            Mode::Strobe => elapsed != reload,
        }
    }

    fn configure(&mut self, control: u8) {
        *self = Self {
            mode: match control >> 1 & 0b111 {
                0 | 1 => Mode::TerminalCount,
                2 | 6 => Mode::Rate,
                3 | 7 => Mode::Square,
                _ => Mode::Strobe,
            },
            access: match control >> 4 & 0b11 {
                1 => Access::Low,
                2 => Access::High,
                _ => Access::Both,
            },
            control: control & 0x3f,
            ..Self::new(self.held)
        };
    }

    fn write(&mut self, value: u8, now: u64) {
        let count = match self.access {
            Access::Low => u16::from(value),
            Access::High => u16::from(value) << 8,
            Access::Both => match self.written_low.take() {
                None => {
                    self.written_low = Some(value);
                    return;
                }
                Some(low) => u16::from_le_bytes([low, value]),
            },
        };
        self.reload = Some(if count == 0 {
            FULL_COUNT
        } else {
            u32::from(count)
        });
        self.origin = now;
        self.held = self.held.map(|_| 0);
    }

    fn read(&mut self, now: u64) -> u8 {
        if let Some(status) = self.latched_status.take() {
            return status;
        }
        let [low, high] = self
            .latched_count
            .unwrap_or_else(|| self.count(now))
            .to_le_bytes();
        let value = match self.access {
            Access::Low => low,
            Access::High => high,
            Access::Both => {
                self.read_high = !self.read_high;
                if self.read_high {
                    return low;
                }
                high
            }
        };
        self.latched_count = None;
        value
    }

    fn latch_count(&mut self, now: u64) {
        self.latched_count = self.latched_count.or_else(|| Some(self.count(now)));
    }

    fn latch_status(&mut self, now: u64) {
        const OUTPUT: u8 = 1 << 7;
        let unloaded = if self.reload.is_none() {
            STATUS_NULL_COUNT
        } else {
            0
        };
        let output = if self.output(now) { OUTPUT } else { 0 };
        self.latched_status = self
            .latched_status
            .or(Some(self.control | unloaded | output));
    }

    fn set_gate(&mut self, open: bool, now: u64) {
        match (open, self.held) {
            (true, Some(held)) => {
                let resumed = match self.mode {
                    Mode::TerminalCount | Mode::Strobe => nanoseconds_until(held, CRYSTAL_HZ),
                    Mode::Rate | Mode::Square => 0,
                };
                self.origin = now.saturating_sub(resumed);
                self.held = None;
            }
            (false, None) => self.held = Some(self.elapsed(now)),
            _ => {}
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Timer {
    tick: Channel,
    speaker: Channel,
    speaker_enabled: bool,
    due: Option<u64>,
}

impl Timer {
    pub(crate) const fn new() -> Self {
        Self {
            tick: Channel::new(None),
            speaker: Channel::new(Some(0)),
            speaker_enabled: false,
            due: None,
        }
    }

    pub(crate) fn deadline(&self) -> Option<u64> {
        self.due.map(|due| {
            self.tick
                .origin
                .saturating_add(nanoseconds_until(due, CRYSTAL_HZ))
        })
    }

    pub(crate) fn postpone(&mut self, now: u64) {
        if let (Mode::Rate | Mode::Square, Some(reload), Some(due)) =
            (self.tick.mode, self.tick.reload, self.due)
        {
            self.due = Some(due.max(self.tick.elapsed(now) + u64::from(reload)));
        }
    }

    pub(crate) fn expire(&mut self, now: u64) -> bool {
        let elapsed = self.tick.elapsed(now);
        if self.due.is_none_or(|due| elapsed < due) {
            return false;
        }
        self.due = match (self.tick.mode, self.tick.reload.map(u64::from)) {
            (Mode::Rate | Mode::Square, Some(reload)) => Some((elapsed / reload + 1) * reload),
            _ => None,
        };
        true
    }

    pub(crate) fn read(&mut self, register: u8, now: u64) -> u8 {
        match register {
            0 => self.tick.read(now),
            2 => self.speaker.read(now),
            _ => OPEN_BUS,
        }
    }

    pub(crate) fn write(&mut self, register: u8, value: u8, now: u64) {
        match register {
            0 => {
                self.tick.write(value, now);
                if self.tick.written_low.is_none() {
                    self.due = self.tick.reload.map(u64::from);
                }
            }
            2 => self.speaker.write(value, now),
            3 => self.command(value, now),
            _ => {}
        }
    }

    fn command(&mut self, value: u8, now: u64) {
        const KEEP_COUNT: u8 = 1 << 5;
        const KEEP_STATUS: u8 = 1 << 4;

        let selected = value >> 6;
        for (index, channel) in [(0, &mut self.tick), (2, &mut self.speaker)] {
            if selected == READ_BACK {
                if value & (2 << index) != 0 {
                    if value & KEEP_COUNT == 0 {
                        channel.latch_count(now);
                    }
                    if value & KEEP_STATUS == 0 {
                        channel.latch_status(now);
                    }
                }
            } else if selected == index {
                if value >> 4 & 0b11 == 0 {
                    channel.latch_count(now);
                } else {
                    channel.configure(value);
                    if index == 0 {
                        self.due = None;
                    }
                }
            }
        }
    }

    pub(crate) fn read_system(&self, now: u64) -> u8 {
        let mut value = 0;
        for (bit, set) in [
            (system::GATE, self.speaker.held.is_none()),
            (system::SPEAKER, self.speaker_enabled),
            (
                system::REFRESH,
                !(now / REFRESH_NANOSECONDS).is_multiple_of(2),
            ),
            (system::OUTPUT, self.speaker.output(now)),
        ] {
            if set {
                value |= bit;
            }
        }
        value
    }

    pub(crate) fn write_system(&mut self, value: u8, now: u64) {
        self.speaker_enabled = value & system::SPEAKER != 0;
        self.speaker.set_gate(value & system::GATE != 0, now);
    }
}
