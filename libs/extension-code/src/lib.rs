#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

mod emitter;
mod encoder;
mod fmt;
mod register;

use extension_form::MAX_INSTRUCTIONS;

pub use emitter::{Emitted, emit};

pub const MAX_CODE_BYTES: usize =
    emitter::FRAMING_BYTES + MAX_INSTRUCTIONS * emitter::LONGEST_OPERATION_BYTES;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EmitError {
    ArrayFull,
    Cost,
    Program,
    VerdictRange,
}

#[cfg(test)]
mod tests;
