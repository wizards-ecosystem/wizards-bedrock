use extension_form::Width;

use crate::EmitError;
use crate::register::{CONTEXT, FRAME, MASK, MachineRegister, VALUE};

const REX: u8 = 0x40;
const REX_W: u8 = 0x48;
const OPERAND_16: u8 = 0x66;
const TWO_BYTE: u8 = 0x0F;
const TRAP: u8 = 0xCC;

const STACK_POINTER: u8 = 4;
const SIB_FOLLOWS: u8 = 4;
const SIB_STACK_POINTER: u8 = 0x24;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Arithmetic {
    Add = 0x01,
    Or = 0x09,
    SubtractBorrow = 0x19,
    And = 0x21,
    Subtract = 0x29,
    Xor = 0x31,
    Compare = 0x39,
    Test = 0x85,
    Move = 0x89,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Shift {
    Left = 4,
    Right = 5,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum Condition {
    Below = 2,
    NotBelow = 3,
    Equal = 4,
    NotEqual = 5,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Label(usize);

#[must_use]
#[derive(Debug)]
pub(crate) struct Branch {
    displacement: usize,
}

const fn rex(prefix: u8, reg: MachineRegister, rm: MachineRegister) -> u8 {
    prefix | reg.high() << 2 | rm.high()
}

const fn rex_rm(prefix: u8, rm: MachineRegister) -> u8 {
    prefix | rm.high()
}

const fn direct(reg: u8, rm: MachineRegister) -> u8 {
    0b11 << 6 | reg << 3 | rm.low()
}

// The first refusal is kept, and `finish` returns it.
#[derive(Debug)]
pub(crate) struct Encoder<'a> {
    code: &'a mut [u8],
    length: usize,
    instructions: u32,
    full: bool,
}

impl<'a> Encoder<'a> {
    pub(crate) const fn new(code: &'a mut [u8]) -> Self {
        Self {
            code,
            length: 0,
            instructions: 0,
            full: false,
        }
    }

    // Fills what the code leaves of the array with traps, so no older bytes follow the code.
    pub(crate) const fn finish(&mut self) -> Result<usize, EmitError> {
        if self.full {
            return Err(EmitError::ArrayFull);
        }
        let mut index = self.length;
        while index < self.code.len() {
            self.code[index] = TRAP;
            index += 1;
        }
        Ok(self.length)
    }

    // Not counted, because no path executes it. It ends what a processor runs speculatively when it
    // goes straight on past a jump or a return.
    pub(crate) const fn trap(&mut self) {
        if self.write(self.length, [TRAP]) {
            self.length += 1;
        }
    }

    pub(crate) const fn charge(&mut self, cost: u32) -> Result<(), EmitError> {
        if self.instructions > cost {
            return Err(EmitError::Cost);
        }
        self.instructions = 0;
        Ok(())
    }

    const fn instruction<const N: usize>(&mut self, bytes: [u8; N]) {
        self.instructions += 1;
        if self.write(self.length, bytes) {
            self.length += N;
        }
    }

    const fn write<const N: usize>(&mut self, at: usize, bytes: [u8; N]) -> bool {
        if let Some((_, rest)) = self.code.split_at_mut_checked(at)
            && let Some((slot, _)) = rest.split_first_chunk_mut::<N>()
        {
            *slot = bytes;
            true
        } else {
            self.full = true;
            false
        }
    }

    pub(crate) const fn arithmetic(
        &mut self,
        operation: Arithmetic,
        to: MachineRegister,
        from: MachineRegister,
    ) {
        self.instruction([
            rex(REX_W, from, to),
            operation as u8,
            direct(from.low(), to),
        ]);
    }

    pub(crate) const fn move_low_half(&mut self, to: MachineRegister, from: MachineRegister) {
        self.instruction([
            rex(REX, from, to),
            Arithmetic::Move as u8,
            direct(from.low(), to),
        ]);
    }

    pub(crate) const fn move_immediate(&mut self, to: MachineRegister, value: u32) {
        let [i0, i1, i2, i3] = value.to_le_bytes();
        self.instruction([rex_rm(REX, to), 0xB8 | to.low(), i0, i1, i2, i3]);
    }

    pub(crate) const fn xor_immediate(&mut self, to: MachineRegister, value: u32) {
        let [i0, i1, i2, i3] = value.to_le_bytes();
        self.instruction([rex_rm(REX, to), 0x81, direct(6, to), i0, i1, i2, i3]);
    }

    pub(crate) const fn shift_left_32(&mut self, register: MachineRegister) {
        self.instruction([rex_rm(REX_W, register), 0xC1, direct(4, register), 32]);
    }

    pub(crate) const fn multiply(&mut self, to: MachineRegister, by: MachineRegister) {
        self.instruction([rex(REX_W, to, by), TWO_BYTE, 0xAF, direct(to.low(), by)]);
    }

    pub(crate) const fn not(&mut self, register: MachineRegister) {
        self.instruction([rex_rm(REX_W, register), 0xF7, direct(2, register)]);
    }

    pub(crate) const fn shift_value_by_mask(&mut self, shift: Shift) {
        const { assert!(matches!(MASK, MachineRegister::Rcx), "shifts count in cl") };
        self.instruction([rex_rm(REX_W, VALUE), 0xD3, direct(shift as u8, VALUE)]);
    }

    pub(crate) const fn compare_immediate(&mut self, left: MachineRegister, right: i32) {
        let [i0, i1, i2, i3] = right.to_le_bytes();
        self.instruction([rex_rm(REX_W, left), 0x81, direct(7, left), i0, i1, i2, i3]);
    }

    pub(crate) const fn set_value_byte(&mut self, condition: Condition) {
        self.instruction([
            rex_rm(REX, VALUE),
            TWO_BYTE,
            0x90 | condition as u8,
            direct(0, VALUE),
        ]);
    }

    pub(crate) const fn extend_value_byte(&mut self, to: MachineRegister) {
        self.instruction([rex(REX, to, VALUE), TWO_BYTE, 0xB6, direct(to.low(), VALUE)]);
    }

    pub(crate) const fn load_context(&mut self, to: MachineRegister, word: u32) {
        let [d0, d1, d2, d3] = (word * 8).to_le_bytes();
        self.instruction([
            rex(REX_W, to, CONTEXT),
            0x8B,
            0b10 << 6 | to.low() << 3 | CONTEXT.low(),
            d0,
            d1,
            d2,
            d3,
        ]);
    }

    pub(crate) const fn mask_from_value_end(&mut self, width: Width) {
        self.instruction([
            rex(REX_W, MASK, VALUE),
            0x8D,
            0b01 << 6 | MASK.low() << 3 | VALUE.low(),
            width as u8,
        ]);
    }

    pub(crate) const fn load_frame_at_value(&mut self, to: MachineRegister, width: Width) {
        let address = to.low() << 3 | SIB_FOLLOWS;
        let index = VALUE.low() << 3 | FRAME.low();
        match width {
            Width::One => {
                self.instruction([rex(REX, to, FRAME), TWO_BYTE, 0xB6, address, index]);
            }
            Width::Two => {
                self.instruction([rex(REX, to, FRAME), TWO_BYTE, 0xB7, address, index]);
            }
            Width::Four => self.instruction([rex(REX, to, FRAME), 0x8B, address, index]),
            Width::Eight => self.instruction([rex(REX_W, to, FRAME), 0x8B, address, index]),
        }
    }

    pub(crate) const fn swap_bytes(&mut self, register: MachineRegister, width: Width) {
        match width {
            Width::One => {}
            Width::Two => self.instruction([
                OPERAND_16,
                rex_rm(REX, register),
                0xC1,
                direct(0, register),
                8,
            ]),
            Width::Four => {
                self.instruction([rex_rm(REX, register), TWO_BYTE, 0xC8 | register.low()]);
            }
            Width::Eight => {
                self.instruction([rex_rm(REX_W, register), TWO_BYTE, 0xC8 | register.low()]);
            }
        }
    }

    pub(crate) const fn push(&mut self, register: MachineRegister) {
        self.instruction([rex_rm(REX, register), 0x50 | register.low()]);
    }

    pub(crate) const fn pop(&mut self, register: MachineRegister) {
        self.instruction([rex_rm(REX, register), 0x58 | register.low()]);
    }

    pub(crate) const fn reserve_stack(&mut self, bytes: i8) {
        self.instruction([
            REX_W,
            0x83,
            0b11 << 6 | 5 << 3 | STACK_POINTER,
            bytes.cast_unsigned(),
        ]);
    }

    pub(crate) const fn release_stack(&mut self, bytes: i8) {
        self.instruction([
            REX_W,
            0x83,
            0b11 << 6 | STACK_POINTER,
            bytes.cast_unsigned(),
        ]);
    }

    pub(crate) const fn set_stack_word(&mut self, offset: i8, value: i32) {
        let [i0, i1, i2, i3] = value.to_le_bytes();
        self.instruction([
            REX_W,
            0xC7,
            0b01 << 6 | SIB_FOLLOWS,
            SIB_STACK_POINTER,
            offset.cast_unsigned(),
            i0,
            i1,
            i2,
            i3,
        ]);
    }

    pub(crate) const fn decrement_stack_word(&mut self, offset: i8) {
        self.instruction([
            REX_W,
            0xFF,
            0b01 << 6 | 1 << 3 | SIB_FOLLOWS,
            SIB_STACK_POINTER,
            offset.cast_unsigned(),
        ]);
    }

    pub(crate) const fn return_to_caller(&mut self) {
        self.instruction([0xC3]);
    }

    pub(crate) const fn here(&self) -> Label {
        Label(self.length)
    }

    pub(crate) const fn jump(&mut self) -> Branch {
        let displacement = self.length + 1;
        self.instruction([0xE9, 0, 0, 0, 0]);
        Branch { displacement }
    }

    pub(crate) const fn jump_if(&mut self, condition: Condition) -> Branch {
        let displacement = self.length + 2;
        self.instruction([TWO_BYTE, 0x80 | condition as u8, 0, 0, 0, 0]);
        Branch { displacement }
    }

    pub(crate) const fn point(&mut self, branch: Branch, target: Label) {
        let next = branch.displacement + 4;
        let distance = target.0.wrapping_sub(next) as u32;
        self.write(branch.displacement, distance.to_le_bytes());
    }
}
