#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

mod fmt;
mod instruction;
mod nesting;
mod translator;

use extension_form::{FormError, MAX_INSTRUCTIONS};

pub use translator::translate;

pub const SLOT_BYTES: usize = 8;
pub const MAX_SLOTS: usize = MAX_INSTRUCTIONS;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EbpfError {
    Length,
    // `slot` counts from the first 8 bytes, as a jump does.
    Refused { slot: usize, reason: Reason },
    Form(FormError),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Reason {
    Instruction,
    Target,
    TooDeep,
    TooLong,
    TooManyRegisters,
    Unwritten,
    ContextPointer,
}

macro_rules! attempt {
    ($result:expr) => {
        match $result {
            Ok(value) => value,
            Err(error) => return Err(error),
        }
    };
}
pub(crate) use attempt;

#[cfg(test)]
mod tests;
