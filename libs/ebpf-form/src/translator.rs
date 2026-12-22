use extension_form::{
    Assembler, Hook, Instruction as Form, MAX_INSTRUCTIONS, MAX_NESTING, Operation, REGISTERS,
    Register, RegisterType, Width, ingress,
};

use crate::instruction::{Comparison, Instruction, Operand, Size, decode, extend, following};
use crate::nesting::Nesting;
use crate::{EbpfError, MAX_SLOTS, Reason, SLOT_BYTES, attempt};

const MAX_STEPS: usize = 4 * MAX_INSTRUCTIONS;

// Places of the translator's table of registers. The first ten are those of eBPF.
const RESULT: usize = 0;
const CONTEXT: usize = 1;
const LAST_CLOBBERED: usize = 5;
const PACKET: usize = 6;
const NUMBERS: usize = 10;
const SCRATCH: usize = 10;
const SECOND_SCRATCH: usize = 11;
const FLAG: usize = 12;

// What an eBPF register holds on the one path that reaches this copy of an instruction.
#[derive(Clone, Copy, Debug)]
enum Value {
    Nothing,
    Context,
    Number,
    Constant(u64),
}

#[derive(Clone, Copy, Debug)]
struct Path {
    slot: usize,
    values: [Value; NUMBERS],
}

impl Path {
    const START: Self = {
        let mut values = [Value::Nothing; NUMBERS];
        values[CONTEXT] = Value::Context;
        Self { slot: 0, values }
    };
}

// Writes the program for `hook` to the front of `program` and returns its length. The result still has
// to pass the checker, which is what decides whether it runs.
pub const fn translate(ebpf: &[u8], hook: Hook, program: &mut [u8]) -> Result<usize, EbpfError> {
    let (slots, rest) = ebpf.as_chunks::<SLOT_BYTES>();
    if !rest.is_empty() || slots.is_empty() || slots.len() > MAX_SLOTS {
        return Err(EbpfError::Length);
    }
    let nesting = attempt!(Nesting::measure(slots, hook));
    let mut translator = Translator {
        assembler: Assembler::new(program, hook),
        hook,
        registers: [None; FLAG + 1],
        taken: 0,
        written: 0,
        path: Path::START,
        waiting: [Path::START; MAX_NESTING],
        depth: 0,
    };
    let mut steps = 0;
    while steps < MAX_STEPS {
        steps += 1;
        let slot = translator.path.slot;
        match translator.step(slots, &nesting) {
            Ok(true) => {}
            Ok(false) => {
                return match translator.assembler.finish() {
                    Ok(length) => Ok(length),
                    Err(error) => Err(EbpfError::Form(error)),
                };
            }
            Err(reason) => return Err(EbpfError::Refused { slot, reason }),
        }
    }
    Err(EbpfError::Refused {
        slot: translator.path.slot,
        reason: Reason::TooLong,
    })
}

#[derive(Debug)]
struct Translator<'a> {
    assembler: Assembler<'a>,
    hook: Hook,
    registers: [Option<Register>; FLAG + 1],
    taken: usize,
    written: usize,
    path: Path,
    // The other side of each open block, which follows the block's end.
    waiting: [Path; MAX_NESTING],
    depth: usize,
}

impl Translator<'_> {
    // Whether more is left to translate.
    const fn step(
        &mut self,
        slots: &[[u8; SLOT_BYTES]],
        nesting: &Nesting,
    ) -> Result<bool, Reason> {
        let slot = self.path.slot;
        if nesting.at(slot).is_none() {
            return Err(Reason::Target);
        }
        let Some(instruction) = decode(slots, slot, self.hook) else {
            return Err(Reason::Instruction);
        };
        self.path.slot = following(slots, slot);
        match instruction {
            Instruction::Binary {
                size,
                operation,
                to,
                operand,
            } => attempt!(self.binary(size, operation, to, operand)),
            Instruction::Negate { size, to } => attempt!(self.negate(size, to)),
            Instruction::Move { size, to, from } => attempt!(self.copy(size, to, from)),
            Instruction::Constant { to, value } => {
                let register = attempt!(self.register(to));
                attempt!(self.constant(register, value));
                self.path.values[to] = Value::Constant(value);
            }
            Instruction::Input { to, base, word } => {
                attempt!(self.context(base));
                let register = attempt!(self.register(to));
                attempt!(self.push(Form::Input { to: register, word }));
                self.path.values[to] = Value::Number;
            }
            Instruction::Load {
                index,
                offset,
                width,
            } => attempt!(self.load(index, offset, width)),
            Instruction::Jump { target } => {
                let Some(target) = target else {
                    return Err(Reason::Target);
                };
                self.path.slot = target;
            }
            Instruction::Branch {
                size,
                comparison,
                when,
                left,
                right,
                target,
            } => {
                let Some(target) = target else {
                    return Err(Reason::Target);
                };
                attempt!(self.compare(size, comparison, left, right));
                attempt!(self.open(nesting, when, target));
            }
            Instruction::Exit => {
                attempt!(self.decide());
                if self.depth == 0 {
                    return Ok(false);
                }
                attempt!(self.push(Form::EndIf));
                self.depth -= 1;
                self.path = self.waiting[self.depth];
            }
        }
        Ok(true)
    }

    const fn push(&mut self, instruction: Form) -> Result<(), Reason> {
        if self.written == MAX_INSTRUCTIONS {
            return Err(Reason::TooLong);
        }
        self.written += 1;
        self.assembler.push(instruction);
        Ok(())
    }

    const fn register(&mut self, place: usize) -> Result<Register, Reason> {
        if let Some(register) = self.registers[place] {
            return Ok(register);
        }
        if self.taken == REGISTERS {
            return Err(Reason::TooManyRegisters);
        }
        self.taken += 1;
        let register = self.assembler.register(if place == FLAG {
            RegisterType::Flag
        } else {
            RegisterType::Word
        });
        self.registers[place] = Some(register);
        Ok(register)
    }

    const fn number(&mut self, register: usize) -> Result<Register, Reason> {
        match self.path.values[register] {
            Value::Nothing => Err(Reason::Unwritten),
            Value::Context => Err(Reason::ContextPointer),
            Value::Number | Value::Constant(_) => self.register(register),
        }
    }

    const fn context(&self, register: usize) -> Result<(), Reason> {
        match self.path.values[register] {
            Value::Context => Ok(()),
            Value::Nothing => Err(Reason::Unwritten),
            Value::Number | Value::Constant(_) => Err(Reason::ContextPointer),
        }
    }

    const fn constant(&mut self, to: Register, value: u64) -> Result<(), Reason> {
        attempt!(self.push(Form::Constant {
            to,
            value: value as u32,
        }));
        let high = (value >> 32) as u32;
        if high == 0 {
            return Ok(());
        }
        self.push(Form::ConstantHigh {
            to,
            from: to,
            value: high,
        })
    }

    const fn operate(
        &mut self,
        operation: Operation,
        to: Register,
        left: Register,
        right: Register,
    ) -> Result<(), Reason> {
        self.push(Form::Binary {
            operation,
            to,
            left,
            right,
        })
    }

    // Uses `mask` for the mask, which may be `to` but not `from`.
    const fn low_half(
        &mut self,
        to: Register,
        from: Register,
        mask: Register,
    ) -> Result<(), Reason> {
        attempt!(self.constant(mask, u32::MAX as u64));
        self.operate(Operation::And, to, from, mask)
    }

    const fn binary(
        &mut self,
        size: Size,
        operation: Operation,
        to: usize,
        operand: Operand,
    ) -> Result<(), Reason> {
        let result = attempt!(self.number(to));
        let count_mask = match (operation, size) {
            (Operation::ShiftLeft | Operation::ShiftRight, Size::Half) => Some(31),
            (Operation::ShiftLeft | Operation::ShiftRight, Size::Full) => Some(63),
            _ => None,
        };
        if matches!((operation, size), (Operation::ShiftRight, Size::Half)) {
            let scratch = attempt!(self.register(SCRATCH));
            attempt!(self.low_half(result, result, scratch));
        }
        let right = match (operand, count_mask) {
            (Operand::Register(from), None) => attempt!(self.number(from)),
            (Operand::Register(from), Some(mask)) => {
                let from = attempt!(self.number(from));
                let scratch = attempt!(self.register(SCRATCH));
                attempt!(self.constant(scratch, mask));
                attempt!(self.operate(Operation::And, scratch, from, scratch));
                scratch
            }
            (Operand::Immediate(immediate), mask) => {
                let scratch = attempt!(self.register(SCRATCH));
                let value = extend(size, immediate);
                let value = match mask {
                    Some(mask) => value & mask,
                    None => value,
                };
                attempt!(self.constant(scratch, value));
                scratch
            }
        };
        attempt!(self.operate(operation, result, result, right));
        self.settle(size, to, result)
    }

    const fn negate(&mut self, size: Size, to: usize) -> Result<(), Reason> {
        let result = attempt!(self.number(to));
        let scratch = attempt!(self.register(SCRATCH));
        attempt!(self.constant(scratch, 0));
        attempt!(self.operate(Operation::Subtract, result, scratch, result));
        self.settle(size, to, result)
    }

    const fn settle(&mut self, size: Size, to: usize, result: Register) -> Result<(), Reason> {
        self.path.values[to] = Value::Number;
        match size {
            Size::Full => Ok(()),
            Size::Half => {
                let scratch = attempt!(self.register(SCRATCH));
                self.low_half(result, result, scratch)
            }
        }
    }

    const fn copy(&mut self, size: Size, to: usize, from: usize) -> Result<(), Reason> {
        match (size, self.path.values[from]) {
            (Size::Full, Value::Context) => self.path.values[to] = Value::Context,
            (Size::Full, value) => {
                let source = attempt!(self.number(from));
                let result = attempt!(self.register(to));
                attempt!(self.push(Form::Move {
                    to: result,
                    from: source,
                }));
                self.path.values[to] = value;
            }
            (Size::Half, _) => {
                let source = attempt!(self.number(from));
                let result = attempt!(self.register(to));
                let scratch = attempt!(self.register(SCRATCH));
                attempt!(self.low_half(result, source, scratch));
                self.path.values[to] = Value::Number;
            }
        }
        Ok(())
    }

    // The offset is a signed 32-bit sum. A negative one becomes 2^31 or more, which no frame reaches.
    const fn load(
        &mut self,
        index: Option<usize>,
        offset: i32,
        width: Width,
    ) -> Result<(), Reason> {
        attempt!(self.context(PACKET));
        let (base, offset) = match index {
            None => {
                let base = attempt!(self.register(RESULT));
                attempt!(self.constant(base, 0));
                (base, offset as u32)
            }
            Some(index) => {
                let index = attempt!(self.number(index));
                let base = attempt!(self.register(SCRATCH));
                attempt!(self.constant(base, extend(Size::Full, offset)));
                attempt!(self.operate(Operation::Add, base, index, base));
                let mask = attempt!(self.register(RESULT));
                attempt!(self.low_half(base, base, mask));
                (base, 0)
            }
        };
        let to = attempt!(self.register(RESULT));
        attempt!(self.push(Form::Load {
            to,
            base,
            offset,
            width,
        }));
        self.path.values[RESULT] = Value::Number;
        let mut clobbered = CONTEXT;
        while clobbered <= LAST_CLOBBERED {
            self.path.values[clobbered] = Value::Nothing;
            clobbered += 1;
        }
        Ok(())
    }

    const fn compare(
        &mut self,
        size: Size,
        comparison: Comparison,
        left: usize,
        right: Operand,
    ) -> Result<(), Reason> {
        let mut left = attempt!(self.number(left));
        if let Size::Half = size {
            let scratch = attempt!(self.register(SCRATCH));
            let second = attempt!(self.register(SECOND_SCRATCH));
            attempt!(self.low_half(second, left, scratch));
            left = second;
        }
        let right = match (right, size) {
            (Operand::Register(from), Size::Full) => attempt!(self.number(from)),
            (Operand::Register(from), Size::Half) => {
                let from = attempt!(self.number(from));
                let scratch = attempt!(self.register(SCRATCH));
                attempt!(self.low_half(scratch, from, scratch));
                scratch
            }
            (Operand::Immediate(immediate), size) => {
                let scratch = attempt!(self.register(SCRATCH));
                attempt!(self.constant(scratch, extend(size, immediate)));
                scratch
            }
        };
        let flag = attempt!(self.register(FLAG));
        match comparison {
            Comparison::Equal => self.operate(Operation::Equal, flag, left, right),
            Comparison::Less => self.operate(Operation::Less, flag, left, right),
            Comparison::Greater => self.operate(Operation::Less, flag, right, left),
            // No bit is shared exactly when taking the shared ones away changes nothing.
            Comparison::Disjoint => {
                let scratch = attempt!(self.register(SCRATCH));
                attempt!(self.operate(Operation::And, scratch, left, right));
                attempt!(self.operate(Operation::Subtract, scratch, left, scratch));
                self.operate(Operation::Equal, flag, scratch, left)
            }
        }
    }

    // Both sides end in a verdict, so the side outside the block runs exactly when the other did not.
    const fn open(&mut self, nesting: &Nesting, when: bool, target: usize) -> Result<(), Reason> {
        let next = self.path.slot;
        let (Some(taken), Some(passed)) = (nesting.at(target), nesting.at(next)) else {
            return Err(Reason::Target);
        };
        if self.depth == MAX_NESTING {
            return Err(Reason::TooDeep);
        }
        let jumps_inside = taken < passed || taken == passed && when;
        let condition = attempt!(self.register(FLAG));
        attempt!(self.push(Form::If { condition }));
        if jumps_inside != when {
            attempt!(self.push(Form::Else));
        }
        let (inside, after) = if jumps_inside {
            (target, next)
        } else {
            (next, target)
        };
        self.waiting[self.depth] = Path {
            slot: after,
            values: self.path.values,
        };
        self.depth += 1;
        self.path.slot = inside;
        Ok(())
    }

    // A packet filter passes a frame when the low 32 bits of its answer are not all zero.
    const fn decide(&mut self) -> Result<(), Reason> {
        let result = attempt!(self.number(RESULT));
        match (self.hook, self.path.values[RESULT]) {
            (Hook::Rights, _) => {}
            (Hook::Ingress, Value::Constant(value)) => {
                return self.push(Form::DecideConstant {
                    verdict: if value as u32 == 0 {
                        ingress::DROP
                    } else {
                        ingress::PASS
                    },
                });
            }
            (Hook::Ingress, _) => {
                let scratch = attempt!(self.register(SCRATCH));
                attempt!(self.low_half(result, result, scratch));
                attempt!(self.operate(Operation::Add, result, result, scratch));
                attempt!(self.constant(scratch, 32));
                attempt!(self.operate(Operation::ShiftRight, result, result, scratch));
            }
        }
        self.push(Form::Decide { verdict: result })
    }
}
