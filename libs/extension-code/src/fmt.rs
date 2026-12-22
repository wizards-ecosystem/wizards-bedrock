use core::fmt;

use crate::EmitError;

impl fmt::Display for EmitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ArrayFull => "the array is too small for the machine code",
            Self::Cost => "an operation took more machine instructions than its cost",
            Self::Program => "the program breaks a rule its checker enforces",
            Self::VerdictRange => "the hook has more verdicts than one comparison can bound",
        })
    }
}

impl core::error::Error for EmitError {}
