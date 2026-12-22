use core::fmt;

use crate::FormError;

impl fmt::Display for FormError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Length => "the program is not a header and a permitted number of instructions",
            Self::Header => "the program header is malformed",
            Self::WrongHook => "the program is written for another hook",
            Self::Effect => "the program observes something its header or its hook does not admit",
            Self::Cost => "the program costs more than its header declares or its hook allows",
            Self::Instruction => "an instruction is not in its one permitted encoding",
            Self::ContextWord => "the program reads a context word the hook does not have",
            Self::WrongType => "an instruction names a register of the wrong type",
            Self::Unwritten => "a register is read before every path has written it",
            Self::TooDeep => "the blocks nest too deeply",
            Self::Unbalanced => "a block is not closed by its own end",
            Self::AfterVerdict => "an instruction follows the verdict",
            Self::NoVerdict => "a path ends without a verdict",
            Self::VerdictInRepeat => "every path through a repeat body gives the verdict",
            Self::ArrayFull => "the array is too small for the program",
            Self::TooManyRegisters => "the program needs more registers than there are",
        })
    }
}

impl core::error::Error for FormError {}
