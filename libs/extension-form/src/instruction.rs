use crate::hook::Effects;

pub(crate) const INSTRUCTION_BYTES: usize = 8;

const LAST_REGISTER: u8 = 7;
const LONGEST_REPEAT: u32 = 256;

mod opcode {
    pub(super) const CONSTANT: u8 = 1;
    pub(super) const CONSTANT_HIGH: u8 = 2;
    pub(super) const MOVE: u8 = 3;
    pub(super) const INPUT: u8 = 14;
    pub(super) const LOAD: u8 = 15;
    pub(super) const IF: u8 = 16;
    pub(super) const ELSE: u8 = 17;
    pub(super) const END_IF: u8 = 18;
    pub(super) const REPEAT: u8 = 19;
    pub(super) const END_REPEAT: u8 = 20;
    pub(super) const DECIDE: u8 = 21;
    pub(super) const DECIDE_CONSTANT: u8 = 22;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RegisterType {
    Word,
    Flag,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Register(u8);

impl Register {
    pub(crate) const FIRST: Self = Self(0);

    pub const fn index(self) -> usize {
        self.0 as usize
    }

    pub(crate) const fn new(index: u32) -> Option<Self> {
        if index <= LAST_REGISTER as u32 {
            Some(Self(index as u8))
        } else {
            None
        }
    }

    pub(crate) const fn bit(self) -> u8 {
        1 << self.0
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Registers {
    pub(crate) words: u8,
    pub(crate) flags: u8,
}

impl Registers {
    pub(crate) const NONE: Self = Self { words: 0, flags: 0 };

    const fn words(bits: u8) -> Self {
        Self {
            words: bits,
            flags: 0,
        }
    }

    const fn flags(bits: u8) -> Self {
        Self {
            words: 0,
            flags: bits,
        }
    }

    pub(crate) const fn all(self) -> u8 {
        self.words | self.flags
    }

    pub(crate) const fn contains(self, other: Self) -> bool {
        other.words & !self.words == 0 && other.flags & !self.flags == 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Access {
    pub(crate) reads: Registers,
    pub(crate) writes: Registers,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Operation {
    Add = 4,
    Subtract = 5,
    Multiply = 6,
    And = 7,
    Or = 8,
    Xor = 9,
    ShiftLeft = 10,
    ShiftRight = 11,
    Equal = 12,
    Less = 13,
}

impl Operation {
    const fn decode(code: u8) -> Option<Self> {
        Some(match code {
            4 => Self::Add,
            5 => Self::Subtract,
            6 => Self::Multiply,
            7 => Self::And,
            8 => Self::Or,
            9 => Self::Xor,
            10 => Self::ShiftLeft,
            11 => Self::ShiftRight,
            12 => Self::Equal,
            13 => Self::Less,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Width {
    One = 1,
    Two = 2,
    Four = 4,
    Eight = 8,
}

impl Width {
    const fn decode(bytes: u8) -> Option<Self> {
        Some(match bytes {
            1 => Self::One,
            2 => Self::Two,
            4 => Self::Four,
            8 => Self::Eight,
            _ => return None,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Instruction {
    Constant {
        to: Register,
        value: u32,
    },
    ConstantHigh {
        to: Register,
        from: Register,
        value: u32,
    },
    Move {
        to: Register,
        from: Register,
    },
    Binary {
        operation: Operation,
        to: Register,
        left: Register,
        right: Register,
    },
    Input {
        to: Register,
        word: u32,
    },
    Load {
        to: Register,
        base: Register,
        offset: u32,
        width: Width,
    },
    If {
        condition: Register,
    },
    Else,
    EndIf,
    Repeat {
        count: u32,
    },
    EndRepeat,
    Decide {
        verdict: Register,
    },
    DecideConstant {
        verdict: u32,
    },
}

impl Instruction {
    pub const fn cost(self) -> u32 {
        match self {
            Self::EndIf => 0,
            Self::Constant { .. }
            | Self::Move { .. }
            | Self::Input { .. }
            | Self::Else
            | Self::Repeat { .. } => 1,
            Self::If { .. } | Self::EndRepeat | Self::DecideConstant { .. } => 2,
            Self::ConstantHigh { .. } => 3,
            Self::Decide { .. } => 4,
            Self::Load { .. } => 16,
            Self::Binary { operation, .. } => match operation {
                Operation::Add
                | Operation::Multiply
                | Operation::And
                | Operation::Or
                | Operation::Xor => 2,
                Operation::Subtract | Operation::Equal | Operation::Less => 3,
                Operation::ShiftLeft | Operation::ShiftRight => 7,
            },
        }
    }

    pub(crate) const fn effect(self) -> Effects {
        match self {
            Self::Input { .. } => Effects::CONTEXT,
            Self::Load { .. } => Effects::FRAME,
            _ => Effects::NONE,
        }
    }

    pub(crate) const fn access(self, declared: Registers) -> Access {
        let (reads, writes) = match self {
            Self::Constant { to, .. } | Self::Input { to, .. } => {
                (Registers::NONE, Registers::words(to.bit()))
            }
            Self::ConstantHigh { to, from, .. } | Self::Load { to, base: from, .. } => {
                (Registers::words(from.bit()), Registers::words(to.bit()))
            }
            Self::Move { to, from } => same_type(declared, from.bit(), to.bit()),
            Self::Binary {
                operation,
                to,
                left,
                right,
            } => {
                let sources = left.bit() | right.bit();
                match operation {
                    Operation::And | Operation::Or | Operation::Xor => {
                        same_type(declared, sources, to.bit())
                    }
                    Operation::Equal | Operation::Less => {
                        (Registers::words(sources), Registers::flags(to.bit()))
                    }
                    Operation::Add
                    | Operation::Subtract
                    | Operation::Multiply
                    | Operation::ShiftLeft
                    | Operation::ShiftRight => {
                        (Registers::words(sources), Registers::words(to.bit()))
                    }
                }
            }
            Self::If { condition } => (Registers::flags(condition.bit()), Registers::NONE),
            Self::Decide { verdict } => (Registers::words(verdict.bit()), Registers::NONE),
            Self::Else
            | Self::EndIf
            | Self::Repeat { .. }
            | Self::EndRepeat
            | Self::DecideConstant { .. } => (Registers::NONE, Registers::NONE),
        };
        Access { reads, writes }
    }

    pub(crate) const fn decode(bytes: [u8; INSTRUCTION_BYTES]) -> Option<Self> {
        let [code, a, b, c, i0, i1, i2, i3] = bytes;
        let immediate = u32::from_le_bytes([i0, i1, i2, i3]);
        Some(match (code, a, b, c, immediate) {
            (opcode::CONSTANT, 0..=LAST_REGISTER, 0, 0, value) => Self::Constant {
                to: Register(a),
                value,
            },
            (opcode::CONSTANT_HIGH, 0..=LAST_REGISTER, 0..=LAST_REGISTER, 0, value) => {
                Self::ConstantHigh {
                    to: Register(a),
                    from: Register(b),
                    value,
                }
            }
            (opcode::MOVE, 0..=LAST_REGISTER, 0..=LAST_REGISTER, 0, 0) => Self::Move {
                to: Register(a),
                from: Register(b),
            },
            (opcode::INPUT, 0..=LAST_REGISTER, 0, 0, word) => Self::Input {
                to: Register(a),
                word,
            },
            (opcode::LOAD, 0..=LAST_REGISTER, 0..=LAST_REGISTER, width, offset) => {
                let Some(width) = Width::decode(width) else {
                    return None;
                };
                Self::Load {
                    to: Register(a),
                    base: Register(b),
                    offset,
                    width,
                }
            }
            (opcode::IF, 0, 0..=LAST_REGISTER, 0, 0) => Self::If {
                condition: Register(b),
            },
            (opcode::ELSE, 0, 0, 0, 0) => Self::Else,
            (opcode::END_IF, 0, 0, 0, 0) => Self::EndIf,
            (opcode::REPEAT, 0, 0, 0, count @ 1..=LONGEST_REPEAT) => Self::Repeat { count },
            (opcode::END_REPEAT, 0, 0, 0, 0) => Self::EndRepeat,
            (opcode::DECIDE, 0, 0..=LAST_REGISTER, 0, 0) => Self::Decide {
                verdict: Register(b),
            },
            (opcode::DECIDE_CONSTANT, 0, 0, 0, verdict) => Self::DecideConstant { verdict },
            (_, 0..=LAST_REGISTER, 0..=LAST_REGISTER, 0..=LAST_REGISTER, 0) => {
                let Some(operation) = Operation::decode(code) else {
                    return None;
                };
                Self::Binary {
                    operation,
                    to: Register(a),
                    left: Register(b),
                    right: Register(c),
                }
            }
            _ => return None,
        })
    }

    pub(crate) const fn encode(self) -> [u8; INSTRUCTION_BYTES] {
        let (code, a, b, c, immediate) = match self {
            Self::Constant { to, value } => (opcode::CONSTANT, to.0, 0, 0, value),
            Self::ConstantHigh { to, from, value } => {
                (opcode::CONSTANT_HIGH, to.0, from.0, 0, value)
            }
            Self::Move { to, from } => (opcode::MOVE, to.0, from.0, 0, 0),
            Self::Binary {
                operation,
                to,
                left,
                right,
            } => (operation as u8, to.0, left.0, right.0, 0),
            Self::Input { to, word } => (opcode::INPUT, to.0, 0, 0, word),
            Self::Load {
                to,
                base,
                offset,
                width,
            } => (opcode::LOAD, to.0, base.0, width as u8, offset),
            Self::If { condition } => (opcode::IF, 0, condition.0, 0, 0),
            Self::Else => (opcode::ELSE, 0, 0, 0, 0),
            Self::EndIf => (opcode::END_IF, 0, 0, 0, 0),
            Self::Repeat { count } => (opcode::REPEAT, 0, 0, 0, count),
            Self::EndRepeat => (opcode::END_REPEAT, 0, 0, 0, 0),
            Self::Decide { verdict } => (opcode::DECIDE, 0, verdict.0, 0, 0),
            Self::DecideConstant { verdict } => (opcode::DECIDE_CONSTANT, 0, 0, 0, verdict),
        };
        let [i0, i1, i2, i3] = immediate.to_le_bytes();
        [code, a, b, c, i0, i1, i2, i3]
    }
}

const fn same_type(declared: Registers, reads: u8, writes: u8) -> (Registers, Registers) {
    if declared.flags & writes != 0 {
        (Registers::flags(reads), Registers::flags(writes))
    } else {
        (Registers::words(reads), Registers::words(writes))
    }
}
