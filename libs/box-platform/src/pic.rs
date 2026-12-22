const CASCADE: u8 = 2;
const LINES: u8 = 8;
const LOWEST_AT_RESET: u8 = LINES - 1;
// Lines 0, 1, 2, 8 and 13 are always edge triggered.
const LEVEL_CAPABLE: [u8; 2] = [0xf8, 0xde];

mod command {
    pub(super) const INITIALIZE: u8 = 1 << 4;
    pub(super) const NEEDS_MODE: u8 = 1;
    pub(super) const SINGLE: u8 = 1 << 1;
    pub(super) const AUTO_END: u8 = 1 << 1;
    pub(super) const STATUS: u8 = 1 << 3;
    pub(super) const SELECT_REGISTER: u8 = 1 << 1;
    pub(super) const IN_SERVICE: u8 = 1;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Expected {
    Mask,
    Vector,
    Cascade,
    Mode,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Chip {
    Master,
    Slave,
}

#[derive(Clone, Copy, Debug)]
struct Controller {
    expected: Expected,
    initialization: u8,
    vector_base: u8,
    lines: u8,
    edges: u8,
    level: u8,
    mask: u8,
    in_service: u8,
    lowest: u8,
    auto_end: bool,
    rotate_on_auto_end: bool,
    read_in_service: bool,
}

impl Controller {
    const RESET: Self = Self {
        expected: Expected::Mask,
        initialization: 0,
        vector_base: 0,
        lines: 0,
        edges: 0,
        level: 0,
        mask: u8::MAX,
        in_service: 0,
        lowest: LOWEST_AT_RESET,
        auto_end: false,
        rotate_on_auto_end: false,
        read_in_service: false,
    };

    fn rank(&self, lines: u8) -> u8 {
        lines
            .rotate_right(u32::from(self.lowest) + 1)
            .trailing_zeros() as u8
    }

    fn line_at(&self, rank: u8) -> u8 {
        (rank + self.lowest + 1) % LINES
    }

    fn requests(&self) -> u8 {
        self.edges | self.lines & self.level
    }

    fn pending(&self, cascaded: u8) -> Option<u8> {
        let rank = self.rank((self.requests() | cascaded) & !self.mask);
        (self.expected == Expected::Mask && rank < self.rank(self.in_service))
            .then(|| self.line_at(rank))
    }

    fn accept(&mut self, line: u8) -> u8 {
        self.edges &= !(1 << line);
        if !self.auto_end {
            self.in_service |= 1 << line;
        } else if self.rotate_on_auto_end {
            self.lowest = line;
        }
        self.vector_base | line
    }

    fn set_line(&mut self, line: u8, high: bool) {
        let bit = 1 << line;
        if high {
            self.edges |= bit & !self.lines & !self.level;
            self.lines |= bit;
        } else {
            self.lines &= !bit;
        }
    }

    fn write_command(&mut self, value: u8) {
        if value & command::INITIALIZE != 0 {
            *self = Self {
                expected: Expected::Vector,
                initialization: value,
                vector_base: self.vector_base,
                lines: self.lines,
                level: self.level,
                mask: 0,
                ..Self::RESET
            };
        } else if value & command::STATUS != 0 {
            if value & command::SELECT_REGISTER != 0 {
                self.read_in_service = value & command::IN_SERVICE != 0;
            }
        } else {
            self.end_of_interrupt(value >> 5, value % LINES);
        }
    }

    fn end_of_interrupt(&mut self, operation: u8, named: u8) {
        const SPECIFIC: u8 = 1 << 1;
        const ROTATE: u8 = 1 << 2;
        const SET_PRIORITY: u8 = ROTATE | SPECIFIC;

        match operation {
            0 | ROTATE => self.rotate_on_auto_end = operation == ROTATE,
            SPECIFIC => {}
            SET_PRIORITY => self.lowest = named,
            _ => {
                let line = if operation & SPECIFIC != 0 {
                    named
                } else {
                    let rank = self.rank(self.in_service);
                    if rank == LINES {
                        return;
                    }
                    self.line_at(rank)
                };
                self.in_service &= !(1 << line);
                if operation & ROTATE != 0 {
                    self.lowest = line;
                }
            }
        }
    }

    fn write_data(&mut self, value: u8) {
        let after_cascade = if self.initialization & command::NEEDS_MODE != 0 {
            Expected::Mode
        } else {
            Expected::Mask
        };
        self.expected = match self.expected {
            Expected::Mask => {
                self.mask = value;
                Expected::Mask
            }
            Expected::Vector => {
                self.vector_base = value & !(LINES - 1);
                if self.initialization & command::SINGLE != 0 {
                    after_cascade
                } else {
                    Expected::Cascade
                }
            }
            Expected::Cascade => after_cascade,
            Expected::Mode => {
                self.auto_end = value & command::AUTO_END != 0;
                Expected::Mask
            }
        };
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct InterruptController {
    master: Controller,
    slave: Controller,
}

impl InterruptController {
    pub(crate) fn new(level_lines: u16) -> Self {
        let [master, slave] = level_lines.to_le_bytes();
        let mut controller = Self {
            master: Controller::RESET,
            slave: Controller::RESET,
        };
        controller.write_trigger(Chip::Master, master);
        controller.write_trigger(Chip::Slave, slave);
        controller
    }

    fn chip_mut(&mut self, chip: Chip) -> &mut Controller {
        match chip {
            Chip::Master => &mut self.master,
            Chip::Slave => &mut self.slave,
        }
    }

    fn cascaded(&self) -> u8 {
        u8::from(self.slave.pending(0).is_some()) << CASCADE
    }

    pub(crate) fn set_line(&mut self, line: u8, high: bool) {
        let chip = if line < LINES {
            Chip::Master
        } else {
            Chip::Slave
        };
        self.chip_mut(chip).set_line(line % LINES, high);
    }

    // Whether the guest has yet to take, end or unmask an interrupt on `line`.
    pub(crate) fn is_busy(&self, line: u8) -> bool {
        let chip = if line < LINES {
            &self.master
        } else {
            &self.slave
        };
        (chip.requests() | chip.in_service | chip.mask) & 1 << (line % LINES) != 0
    }

    pub(crate) fn pulse(&mut self, line: u8) {
        self.set_line(line, true);
        self.set_line(line, false);
    }

    pub(crate) fn pending(&self) -> bool {
        self.master.pending(self.cascaded()).is_some()
    }

    // The line the processor takes, and its vector.
    pub(crate) fn acknowledge(&mut self) -> Option<(u8, u8)> {
        let line = self.master.pending(self.cascaded())?;
        if line != CASCADE {
            return Some((line, self.master.accept(line)));
        }
        let inner = self.slave.pending(0)?;
        self.master.accept(line);
        Some((LINES + inner, self.slave.accept(inner)))
    }

    pub(crate) fn read_command(&self, chip: Chip) -> u8 {
        let (controller, cascaded) = match chip {
            Chip::Master => (&self.master, self.cascaded()),
            Chip::Slave => (&self.slave, 0),
        };
        if controller.read_in_service {
            controller.in_service
        } else {
            controller.requests() | cascaded
        }
    }

    pub(crate) fn read_mask(&self, chip: Chip) -> u8 {
        match chip {
            Chip::Master => self.master.mask,
            Chip::Slave => self.slave.mask,
        }
    }

    pub(crate) fn read_trigger(&self, chip: Chip) -> u8 {
        match chip {
            Chip::Master => self.master.level,
            Chip::Slave => self.slave.level,
        }
    }

    pub(crate) fn write_command(&mut self, chip: Chip, value: u8) {
        self.chip_mut(chip).write_command(value);
    }

    pub(crate) fn write_data(&mut self, chip: Chip, value: u8) {
        self.chip_mut(chip).write_data(value);
    }

    pub(crate) fn write_trigger(&mut self, chip: Chip, value: u8) {
        let [master, slave] = LEVEL_CAPABLE;
        let capable = match chip {
            Chip::Master => master,
            Chip::Slave => slave,
        };
        let controller = self.chip_mut(chip);
        controller.level = value & capable;
        controller.edges &= !controller.level;
    }
}
