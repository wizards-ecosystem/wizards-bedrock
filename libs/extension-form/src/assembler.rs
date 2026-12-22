use crate::FormError;
use crate::checker::infer_cost;
use crate::header::{HEADER_BYTES, Header};
use crate::hook::{Effects, Hook};
use crate::instruction::{INSTRUCTION_BYTES, Instruction, Register, RegisterType, Registers};

// The first refusal is kept, and `finish` returns it.
#[derive(Debug)]
pub struct Assembler<'a> {
    program: &'a mut [u8],
    code_bytes: usize,
    header: Header,
    refused: Option<FormError>,
}

impl<'a> Assembler<'a> {
    pub const fn new(program: &'a mut [u8], hook: Hook) -> Self {
        Self {
            program,
            code_bytes: 0,
            header: Header {
                hook,
                effects: Effects::NONE,
                registers: Registers::NONE,
                cost: 0,
            },
            refused: None,
        }
    }

    pub const fn register(&mut self, kind: RegisterType) -> Register {
        let next = self.header.registers.all().count_ones();
        let Some(register) = Register::new(next) else {
            self.refuse(FormError::TooManyRegisters);
            return Register::FIRST;
        };
        match kind {
            RegisterType::Word => self.header.registers.words |= register.bit(),
            RegisterType::Flag => self.header.registers.flags |= register.bit(),
        }
        register
    }

    pub const fn constant(&mut self, to: Register, value: u64) {
        self.push(Instruction::Constant {
            to,
            value: value as u32,
        });
        let high = (value >> 32) as u32;
        if high != 0 {
            self.push(Instruction::ConstantHigh {
                to,
                from: to,
                value: high,
            });
        }
    }

    pub const fn push(&mut self, instruction: Instruction) {
        let slot = match self.program.split_first_chunk_mut::<HEADER_BYTES>() {
            Some((_, code)) => match code.split_at_mut_checked(self.code_bytes) {
                Some((_, free)) => free.split_first_chunk_mut::<INSTRUCTION_BYTES>(),
                None => None,
            },
            None => None,
        };
        let Some((slot, _)) = slot else {
            self.refuse(FormError::ArrayFull);
            return;
        };
        *slot = instruction.encode();
        self.code_bytes += INSTRUCTION_BYTES;
        self.header.effects = self.header.effects.with(instruction.effect());
    }

    // Writes the header with the exact cost and returns the program's length.
    pub const fn finish(mut self) -> Result<usize, FormError> {
        if let Some(refused) = self.refused {
            return Err(refused);
        }
        let Some((header, code)) = self.program.split_first_chunk_mut::<HEADER_BYTES>() else {
            return Err(FormError::ArrayFull);
        };
        let Some((code, _)) = code.split_at_checked(self.code_bytes) else {
            return Err(FormError::ArrayFull);
        };
        self.header.cost = match infer_cost(self.header, code) {
            Ok(cost) => cost,
            Err(error) => return Err(error),
        };
        if self.header.cost > self.header.hook.descriptor().cost_limit {
            return Err(FormError::Cost);
        }
        *header = self.header.encode();
        Ok(HEADER_BYTES + self.code_bytes)
    }

    const fn refuse(&mut self, error: FormError) {
        if self.refused.is_none() {
            self.refused = Some(error);
        }
    }
}
