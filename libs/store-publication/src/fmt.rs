use core::fmt;

use crate::Error;

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Io => "image store I/O failed",
            Self::Corrupt => "inconsistent image store",
            Self::Capacity => "image store capacity exhausted",
            Self::Unclaimed => "image store has no owner",
            Self::WrongOwner => "image store belongs to another owner",
            Self::NotFound => "image digest is absent",
            Self::Bounds => "image or transfer is out of range",
            Self::DigestMismatch => "image bytes do not match the supplied digest",
        })
    }
}

impl core::error::Error for Error {}
