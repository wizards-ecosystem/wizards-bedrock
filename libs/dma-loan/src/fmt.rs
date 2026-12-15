use core::fmt;

use crate::{ClaimRefusal, PrepareRefusal};

impl fmt::Display for PrepareRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotDma => "the object has no DMA pages",
            Self::Busy => "a loan or a foreign mapping still holds the pages",
            Self::Retained => "the device may still reach the pages",
        })
    }
}

impl core::error::Error for PrepareRefusal {}

impl fmt::Display for ClaimRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Denied => "the world has no active loan",
            Self::Full => "no mapper slot is free",
        })
    }
}

impl core::error::Error for ClaimRefusal {}
