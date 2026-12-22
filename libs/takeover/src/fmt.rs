use core::fmt;

use crate::wire::{Fault, Malformed, Secret};

impl fmt::Display for Malformed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("arbiter datagram of no known form")
    }
}

impl core::error::Error for Malformed {}

impl fmt::Display for Fault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Short => "stream ends inside a link message",
            Self::Malformed => "link message of no known form",
        })
    }
}

impl core::error::Error for Fault {}

impl fmt::Debug for Secret<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} bytes", self.0.len())
    }
}
