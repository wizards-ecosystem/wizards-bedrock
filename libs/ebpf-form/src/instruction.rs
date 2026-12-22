use extension_form::{Hook, Operation, Width};

use crate::SLOT_BYTES;

// The tenth register points to the stack, which no program has here.
const LAST_REGISTER: u8 = 9;
const CONTEXT_WORD_BYTES: usize = 8;

const REGISTER_OPERAND: u8 = 0x08;

mod class {
    pub(super) const ARITHMETIC_HALF: u8 = 0x04;
    pub(super) const JUMP: u8 = 0x05;
    pub(super) const JUMP_HALF: u8 = 0x06;
    pub(super) const ARITHMETIC: u8 = 0x07;
}

mod arithmetic {
    pub(super) const ADD: u8 = 0x00;
    pub(super) const SUBTRACT: u8 = 0x10;
    pub(super) const MULTIPLY: u8 = 0x20;
    pub(super) const OR: u8 = 0x40;
    pub(super) const AND: u8 = 0x50;
    pub(super) const SHIFT_LEFT: u8 = 0x60;
    pub(super) const SHIFT_RIGHT: u8 = 0x70;
    pub(super) const NEGATE: u8 = 0x80;
    pub(super) const XOR: u8 = 0xa0;
    pub(super) const MOVE: u8 = 0xb0;
}

mod jump {
    pub(super) const IF_EQUAL: u8 = 0x10;
    pub(super) const IF_GREATER: u8 = 0x20;
    pub(super) const IF_NOT_LESS: u8 = 0x30;
    pub(super) const IF_SHARED_BITS: u8 = 0x40;
    pub(super) const IF_NOT_EQUAL: u8 = 0x50;
    pub(super) const IF_LESS: u8 = 0xa0;
    pub(super) const IF_NOT_GREATER: u8 = 0xb0;
}

mod opcode {
    pub(super) const SECOND_HALF: u8 = 0x00;
    pub(super) const WIDE_CONSTANT: u8 = 0x18;
    pub(super) const FRAME_WORD: u8 = 0x20;
    pub(super) const FRAME_HALF: u8 = 0x28;
    pub(super) const FRAME_BYTE: u8 = 0x30;
    pub(super) const FRAME_WORD_AT: u8 = 0x40;
    pub(super) const FRAME_HALF_AT: u8 = 0x48;
    pub(super) const FRAME_BYTE_AT: u8 = 0x50;
    pub(super) const LOAD_DOUBLE: u8 = 0x79;
    pub(super) const JUMP: u8 = 0x05;
    pub(super) const JUMP_FAR: u8 = 0x06;
    pub(super) const EXIT: u8 = 0x95;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Size {
    Half,
    Full,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Operand {
    Register(usize),
    Immediate(i32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Comparison {
    Equal,
    Less,
    Greater,
    Disjoint,
}

// Registers are 0 to 9 and slots are absolute.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Instruction {
    Binary {
        size: Size,
        operation: Operation,
        to: usize,
        operand: Operand,
    },
    Negate {
        size: Size,
        to: usize,
    },
    Move {
        size: Size,
        to: usize,
        from: usize,
    },
    Constant {
        to: usize,
        value: u64,
    },
    Input {
        to: usize,
        base: usize,
        word: u32,
    },
    Load {
        index: Option<usize>,
        offset: i32,
        width: Width,
    },
    Jump {
        target: Option<usize>,
    },
    // Jumps when the comparison holds, or when it does not if `when` is false.
    Branch {
        size: Size,
        comparison: Comparison,
        when: bool,
        left: usize,
        right: Operand,
        target: Option<usize>,
    },
    Exit,
}

pub(crate) const fn is_second_half(slots: &[[u8; SLOT_BYTES]], slot: usize) -> bool {
    slots[slot][0] == opcode::SECOND_HALF
}

// The slot after an instruction that does not jump.
pub(crate) const fn following(slots: &[[u8; SLOT_BYTES]], slot: usize) -> usize {
    if slots[slot][0] == opcode::WIDE_CONSTANT {
        slot + 2
    } else {
        slot + 1
    }
}

pub(crate) const fn extend(size: Size, immediate: i32) -> u64 {
    match size {
        Size::Half => immediate as u32 as u64,
        Size::Full => immediate as i64 as u64,
    }
}

// Requires `slot` to be inside `slots`.
pub(crate) const fn decode(
    slots: &[[u8; SLOT_BYTES]],
    slot: usize,
    hook: Hook,
) -> Option<Instruction> {
    let [code, registers, o0, o1, i0, i1, i2, i3] = slots[slot];
    let (to, from) = (registers & 0x0f, registers >> 4);
    if to > LAST_REGISTER || from > LAST_REGISTER {
        return None;
    }
    let offset = i16::from_le_bytes([o0, o1]);
    let immediate = i32::from_le_bytes([i0, i1, i2, i3]);
    Some(match (code, to, from, offset, immediate) {
        (opcode::EXIT, 0, 0, 0, 0) => Instruction::Exit,
        (opcode::JUMP, 0, 0, distance, 0) => Instruction::Jump {
            target: ahead(slot, distance as i32),
        },
        (opcode::JUMP_FAR, 0, 0, 0, distance) => Instruction::Jump {
            target: ahead(slot, distance),
        },
        (opcode::WIDE_CONSTANT, to, 0, 0, low) => {
            if slot + 1 >= slots.len() {
                return None;
            }
            let [opcode::SECOND_HALF, 0, 0, 0, h0, h1, h2, h3] = slots[slot + 1] else {
                return None;
            };
            let high = u32::from_le_bytes([h0, h1, h2, h3]);
            Instruction::Constant {
                to: to as usize,
                value: ((high as u64) << 32) | low as u32 as u64,
            }
        }
        (opcode::LOAD_DOUBLE, to, base, offset, 0) => {
            let offset = offset as u16 as usize;
            let word = offset / CONTEXT_WORD_BYTES;
            if !matches!(hook, Hook::Rights)
                || !offset.is_multiple_of(CONTEXT_WORD_BYTES)
                || word >= hook.descriptor().context_words
            {
                return None;
            }
            Instruction::Input {
                to: to as usize,
                base: base as usize,
                word: word as u32,
            }
        }
        (
            opcode::FRAME_WORD
            | opcode::FRAME_HALF
            | opcode::FRAME_BYTE
            | opcode::FRAME_WORD_AT
            | opcode::FRAME_HALF_AT
            | opcode::FRAME_BYTE_AT,
            0,
            from,
            0,
            offset,
        ) => {
            let (width, indexed) = match code {
                opcode::FRAME_WORD => (Width::Four, false),
                opcode::FRAME_HALF => (Width::Two, false),
                opcode::FRAME_BYTE => (Width::One, false),
                opcode::FRAME_WORD_AT => (Width::Four, true),
                opcode::FRAME_HALF_AT => (Width::Two, true),
                _ => (Width::One, true),
            };
            if !matches!(hook, Hook::Ingress) || !indexed && (from != 0 || offset < 0) {
                return None;
            }
            Instruction::Load {
                index: if indexed { Some(from as usize) } else { None },
                offset,
                width,
            }
        }
        _ => {
            let to = to as usize;
            let operand = match (code & REGISTER_OPERAND, from, immediate) {
                (0, 0, immediate) => Operand::Immediate(immediate),
                (REGISTER_OPERAND, from, 0) => Operand::Register(from as usize),
                _ => return None,
            };
            let (class, code) = (code & 0x07, code & 0xf0);
            match (class, offset) {
                (class::ARITHMETIC, 0) => return arithmetic(Size::Full, code, to, operand),
                (class::ARITHMETIC_HALF, 0) => return arithmetic(Size::Half, code, to, operand),
                (class::JUMP, distance) => {
                    return branch(Size::Full, code, to, operand, ahead(slot, distance as i32));
                }
                (class::JUMP_HALF, distance) => {
                    return branch(Size::Half, code, to, operand, ahead(slot, distance as i32));
                }
                _ => return None,
            }
        }
    })
}

const fn ahead(slot: usize, distance: i32) -> Option<usize> {
    if distance < 0 {
        None
    } else {
        (slot + 1).checked_add(distance as usize)
    }
}

const fn arithmetic(size: Size, code: u8, to: usize, operand: Operand) -> Option<Instruction> {
    let operation = match (code, operand) {
        (arithmetic::ADD, _) => Operation::Add,
        (arithmetic::SUBTRACT, _) => Operation::Subtract,
        (arithmetic::MULTIPLY, _) => Operation::Multiply,
        (arithmetic::OR, _) => Operation::Or,
        (arithmetic::AND, _) => Operation::And,
        (arithmetic::XOR, _) => Operation::Xor,
        (arithmetic::SHIFT_LEFT, _) => Operation::ShiftLeft,
        (arithmetic::SHIFT_RIGHT, _) => Operation::ShiftRight,
        (arithmetic::NEGATE, Operand::Immediate(0)) => {
            return Some(Instruction::Negate { size, to });
        }
        (arithmetic::MOVE, Operand::Register(from)) => {
            return Some(Instruction::Move { size, to, from });
        }
        (arithmetic::MOVE, Operand::Immediate(immediate)) => {
            return Some(Instruction::Constant {
                to,
                value: extend(size, immediate),
            });
        }
        _ => return None,
    };
    Some(Instruction::Binary {
        size,
        operation,
        to,
        operand,
    })
}

const fn branch(
    size: Size,
    code: u8,
    left: usize,
    right: Operand,
    target: Option<usize>,
) -> Option<Instruction> {
    let (comparison, when) = match code {
        jump::IF_EQUAL => (Comparison::Equal, true),
        jump::IF_NOT_EQUAL => (Comparison::Equal, false),
        jump::IF_GREATER => (Comparison::Greater, true),
        jump::IF_NOT_GREATER => (Comparison::Greater, false),
        jump::IF_LESS => (Comparison::Less, true),
        jump::IF_NOT_LESS => (Comparison::Less, false),
        jump::IF_SHARED_BITS => (Comparison::Disjoint, false),
        _ => return None,
    };
    Some(Instruction::Branch {
        size,
        comparison,
        when,
        left,
        right,
        target,
    })
}
