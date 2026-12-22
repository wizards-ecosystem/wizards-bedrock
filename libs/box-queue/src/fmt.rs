use core::fmt;

use crate::Fault;
use crate::queue::Broken;

impl fmt::Display for Fault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the range is outside guest memory or the request")
    }
}

impl core::error::Error for Fault {}

impl From<Fault> for Broken {
    fn from(_: Fault) -> Self {
        Self
    }
}
