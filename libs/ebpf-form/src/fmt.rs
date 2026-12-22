use core::fmt;

use crate::{EbpfError, Reason};

impl fmt::Display for EbpfError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Length => {
                formatter.write_str("the program is not a permitted number of whole eBPF slots")
            }
            Self::Refused { slot, reason } => write!(formatter, "eBPF slot {slot}: {reason}"),
            Self::Form(error) => write!(formatter, "the translated program is refused: {error}"),
        }
    }
}

impl core::error::Error for EbpfError {}

impl fmt::Display for Reason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Instruction => "the instruction is malformed or outside the subset of the hook",
            Self::Target => "the next instruction or the target is not a later instruction",
            Self::TooDeep => "the branches from here nest too deeply",
            Self::TooLong => "the program is too long once each branch has its own copy",
            Self::TooManyRegisters => "the program needs more registers than the form has",
            Self::Unwritten => "a register is read that holds nothing on this path",
            Self::ContextPointer => "the context pointer is not where it must be, or is no number",
        })
    }
}
