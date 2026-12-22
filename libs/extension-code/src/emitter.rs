use extension_form::{
    Checked, Descriptor, ENTRY_COST, EXIT_COST, Instruction, MAX_NESTING, Operation, Register,
    Width,
};

use crate::EmitError;
use crate::encoder::{Arithmetic, Branch, Condition, Encoder, Label, Shift};
use crate::register::{FRAME_LENGTH, MASK, MachineRegister, SAVED, VALUE, home};

pub(crate) const FRAMING_BYTES: usize = 38;
pub(crate) const LONGEST_OPERATION_BYTES: usize = 72;

const COUNTER_BYTES: usize = 8;
// The extra word aligns the stack to 16 bytes after the return address and the saved registers.
const STACK_BYTES: i8 = (MAX_NESTING * COUNTER_BYTES + 8) as i8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Emitted {
    length: usize,
}

impl Emitted {
    pub const fn length(self) -> usize {
        self.length
    }
}

// The code starts at the front of the array and traps fill the rest. On an error the array holds no
// usable code. `blind` is random, so that whoever wrote the program cannot choose bytes of its code.
pub const fn emit(
    program: &Checked<'_>,
    blind: u32,
    code: &mut [u8],
) -> Result<Emitted, EmitError> {
    let mut emitter = match Emitter::enter(code, blind, program.hook().descriptor()) {
        Ok(emitter) => emitter,
        Err(error) => return Err(error),
    };
    let mut index = 0;
    while index < program.instruction_count() {
        let Some(instruction) = program.instruction(index) else {
            return Err(EmitError::Program);
        };
        if let Err(error) = emitter.instruction(instruction) {
            return Err(error);
        }
        if let Err(error) = emitter.encoder.charge(instruction.cost()) {
            return Err(error);
        }
        index += 1;
    }
    if emitter.depth != 0 {
        return Err(EmitError::Program);
    }
    emitter.encoder.trap();
    match emitter.encoder.finish() {
        Ok(length) => Ok(Emitted { length }),
        Err(error) => Err(error),
    }
}

#[derive(Debug)]
enum Block {
    Then { otherwise: Branch },
    Else { end: Branch },
    Repeat { body: Label },
}

#[derive(Debug)]
struct Emitter<'a> {
    encoder: Encoder<'a>,
    blind: u32,
    blocks: [Option<Block>; MAX_NESTING],
    depth: usize,
    hook: Descriptor,
    closed: Label,
    leave: Label,
}

impl<'a> Emitter<'a> {
    // Both exits come before the body, so every branch to them goes back to a known place.
    const fn enter(code: &'a mut [u8], blind: u32, hook: Descriptor) -> Result<Self, EmitError> {
        if hook.verdicts > i32::MAX as u32 {
            return Err(EmitError::VerdictRange);
        }
        let mut encoder = Encoder::new(code);
        let mut index = 0;
        while index < SAVED.len() {
            encoder.push(SAVED[index]);
            index += 1;
        }
        encoder.reserve_stack(STACK_BYTES);
        let body = encoder.jump();
        if let Err(error) = encoder.charge(ENTRY_COST) {
            return Err(error);
        }

        let closed = encoder.here();
        encoder.move_immediate(VALUE, hook.closed);
        let leave = encoder.here();
        encoder.release_stack(STACK_BYTES);
        while index > 0 {
            index -= 1;
            encoder.pop(SAVED[index]);
        }
        encoder.return_to_caller();
        encoder.trap();
        if let Err(error) = encoder.charge(EXIT_COST) {
            return Err(error);
        }

        let start = encoder.here();
        encoder.point(body, start);
        Ok(Self {
            encoder,
            blind,
            blocks: [const { None }; MAX_NESTING],
            depth: 0,
            hook,
            closed,
            leave,
        })
    }

    const fn instruction(&mut self, instruction: Instruction) -> Result<(), EmitError> {
        match instruction {
            Instruction::Constant { to, value } => self.move_blinded(home(to), value),
            Instruction::ConstantHigh { to, from, value } => {
                self.encoder.move_low_half(home(to), home(from));
                self.move_blinded(MASK, value);
                self.encoder.shift_left_32(MASK);
                self.encoder.arithmetic(Arithmetic::Or, home(to), MASK);
            }
            Instruction::Move { to, from } => {
                self.encoder
                    .arithmetic(Arithmetic::Move, home(to), home(from));
            }
            Instruction::Binary {
                operation,
                to,
                left,
                right,
            } => self.binary(operation, to, left, right),
            Instruction::Input { to, word } => {
                if word as usize >= self.hook.context_words {
                    return Err(EmitError::Program);
                }
                self.encoder.load_context(home(to), word);
            }
            Instruction::Load {
                to,
                base,
                offset,
                width,
            } => self.load(to, base, offset, width),
            Instruction::If { condition } => {
                self.encoder
                    .arithmetic(Arithmetic::Test, home(condition), home(condition));
                let otherwise = self.encoder.jump_if(Condition::Equal);
                return self.open(Block::Then { otherwise });
            }
            Instruction::Else => {
                let Some(Block::Then { otherwise }) = self.close() else {
                    return Err(EmitError::Program);
                };
                let end = self.encoder.jump();
                let start = self.encoder.here();
                self.encoder.point(otherwise, start);
                return self.open(Block::Else { end });
            }
            Instruction::EndIf => {
                let Some(Block::Then { otherwise: branch } | Block::Else { end: branch }) =
                    self.close()
                else {
                    return Err(EmitError::Program);
                };
                let end = self.encoder.here();
                self.encoder.point(branch, end);
            }
            Instruction::Repeat { count } => {
                if count == 0 || count > i32::MAX as u32 {
                    return Err(EmitError::Program);
                }
                self.encoder
                    .set_stack_word(counter_offset(self.depth), count as i32);
                let body = self.encoder.here();
                return self.open(Block::Repeat { body });
            }
            Instruction::EndRepeat => {
                let Some(Block::Repeat { body }) = self.close() else {
                    return Err(EmitError::Program);
                };
                self.encoder
                    .decrement_stack_word(counter_offset(self.depth));
                let again = self.encoder.jump_if(Condition::NotEqual);
                self.encoder.point(again, body);
            }
            Instruction::Decide { verdict } => {
                self.encoder
                    .arithmetic(Arithmetic::Move, VALUE, home(verdict));
                self.encoder
                    .compare_immediate(VALUE, self.hook.verdicts as i32);
                self.close_if(Condition::NotBelow);
                self.leave();
            }
            Instruction::DecideConstant { verdict } => {
                let verdict = if verdict < self.hook.verdicts {
                    verdict
                } else {
                    self.hook.closed
                };
                self.encoder.move_immediate(VALUE, verdict);
                self.leave();
            }
        }
        Ok(())
    }

    const fn binary(
        &mut self,
        operation: Operation,
        to: Register,
        left: Register,
        right: Register,
    ) {
        match operation {
            Operation::Add => self.commutative(Arithmetic::Add, to, left, right),
            Operation::And => self.commutative(Arithmetic::And, to, left, right),
            Operation::Or => self.commutative(Arithmetic::Or, to, left, right),
            Operation::Xor => self.commutative(Arithmetic::Xor, to, left, right),
            Operation::Multiply => {
                let other = self.first_operand(to, left, right);
                self.encoder.multiply(home(to), home(other));
            }
            Operation::Subtract => {
                self.encoder.arithmetic(Arithmetic::Move, VALUE, home(left));
                self.encoder
                    .arithmetic(Arithmetic::Subtract, VALUE, home(right));
                self.encoder.arithmetic(Arithmetic::Move, home(to), VALUE);
            }
            Operation::ShiftLeft => self.shift(Shift::Left, to, left, right),
            Operation::ShiftRight => self.shift(Shift::Right, to, left, right),
            Operation::Equal => self.compare(Condition::Equal, to, left, right),
            Operation::Less => self.compare(Condition::Below, to, left, right),
        }
    }

    const fn commutative(
        &mut self,
        operation: Arithmetic,
        to: Register,
        left: Register,
        right: Register,
    ) {
        let other = self.first_operand(to, left, right);
        self.encoder.arithmetic(operation, home(to), home(other));
    }

    // Puts one operand in `to` without losing the other, which it returns.
    const fn first_operand(&mut self, to: Register, left: Register, right: Register) -> Register {
        if to.index() == right.index() {
            return left;
        }
        self.encoder
            .arithmetic(Arithmetic::Move, home(to), home(left));
        right
    }

    // The processor takes the count modulo 64, so a count of 64 or more clears the result.
    const fn shift(&mut self, shift: Shift, to: Register, left: Register, count: Register) {
        self.encoder.arithmetic(Arithmetic::Move, MASK, home(count));
        self.encoder.arithmetic(Arithmetic::Move, VALUE, home(left));
        self.encoder.shift_value_by_mask(shift);
        self.encoder.compare_immediate(MASK, 64);
        self.mask_value_with_carry();
        self.encoder.arithmetic(Arithmetic::Move, home(to), VALUE);
    }

    const fn compare(
        &mut self,
        condition: Condition,
        to: Register,
        left: Register,
        right: Register,
    ) {
        self.encoder
            .arithmetic(Arithmetic::Compare, home(left), home(right));
        self.encoder.set_value_byte(condition);
        self.encoder.extend_value_byte(home(to));
    }

    // The masks come from the comparisons, so past a mispredicted branch the offset is in range or 0.
    const fn load(&mut self, to: Register, base: Register, offset: u32, width: Width) {
        self.encoder.arithmetic(Arithmetic::Move, VALUE, home(base));
        self.move_blinded(MASK, offset);
        self.encoder.arithmetic(Arithmetic::Add, VALUE, MASK);
        self.close_if(Condition::Below);
        self.encoder
            .arithmetic(Arithmetic::Compare, VALUE, FRAME_LENGTH);
        self.close_if(Condition::NotBelow);
        self.mask_value_with_carry();
        self.encoder.mask_from_value_end(width);
        self.encoder
            .arithmetic(Arithmetic::Compare, FRAME_LENGTH, MASK);
        self.close_if(Condition::Below);
        self.encoder
            .arithmetic(Arithmetic::SubtractBorrow, MASK, MASK);
        self.encoder.not(MASK);
        self.encoder.arithmetic(Arithmetic::And, VALUE, MASK);
        self.encoder.load_frame_at_value(home(to), width);
        self.encoder.swap_bytes(home(to), width);
    }

    const fn move_blinded(&mut self, to: MachineRegister, value: u32) {
        self.encoder.move_immediate(to, value ^ self.blind);
        self.encoder.xor_immediate(to, self.blind);
    }

    const fn mask_value_with_carry(&mut self) {
        self.encoder
            .arithmetic(Arithmetic::SubtractBorrow, MASK, MASK);
        self.encoder.arithmetic(Arithmetic::And, VALUE, MASK);
    }

    const fn close_if(&mut self, condition: Condition) {
        let branch = self.encoder.jump_if(condition);
        self.encoder.point(branch, self.closed);
    }

    const fn leave(&mut self) {
        let branch = self.encoder.jump();
        self.encoder.point(branch, self.leave);
        self.encoder.trap();
    }

    const fn open(&mut self, block: Block) -> Result<(), EmitError> {
        if self.depth >= MAX_NESTING {
            return Err(EmitError::Program);
        }
        self.blocks[self.depth] = Some(block);
        self.depth += 1;
        Ok(())
    }

    const fn close(&mut self) -> Option<Block> {
        if self.depth == 0 {
            return None;
        }
        self.depth -= 1;
        self.blocks[self.depth].take()
    }
}

// Each block has its own word, so a repeat never shares a counter with one around it.
const fn counter_offset(depth: usize) -> i8 {
    (depth * COUNTER_BYTES) as i8
}
