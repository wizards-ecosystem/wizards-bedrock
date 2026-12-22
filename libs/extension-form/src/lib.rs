#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

mod assembler;
mod checker;
mod fmt;
mod header;
mod hook;
mod instruction;

pub use assembler::Assembler;
pub use checker::{Checked, check};
pub use hook::{Descriptor, Hook, ingress, rights};
pub use instruction::{Instruction, Operation, Register, RegisterType, Width};

pub const MAX_PROGRAM_BYTES: usize =
    header::HEADER_BYTES + MAX_INSTRUCTIONS * instruction::INSTRUCTION_BYTES;
pub const MAX_NESTING: usize = 8;
pub const REGISTERS: usize = 8;
pub const MAX_INSTRUCTIONS: usize = 448;

pub const ENTRY_COST: u32 = 8;
pub const EXIT_COST: u32 = 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FormError {
    Length,
    Header,
    WrongHook,
    Effect,
    Cost,
    Instruction,
    ContextWord,
    WrongType,
    Unwritten,
    TooDeep,
    Unbalanced,
    AfterVerdict,
    NoVerdict,
    VerdictInRepeat,
    ArrayFull,
    TooManyRegisters,
}

#[cfg(test)]
mod tests;
