use core::fmt;

use crate::{CapacityError, PairError, SharedLayoutError};

impl fmt::Display for SharedLayoutError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Empty => formatter.write_str("a shared-ring layout cannot be empty"),
            Self::PublicationRangeOverflow(at) => {
                write!(formatter, "the publication word at {at} overflows")
            }
            Self::PublicationOutOfBounds(at) => {
                write!(
                    formatter,
                    "the publication word at {at} leaves the allocation"
                )
            }
            Self::PublicationMisaligned(at) => {
                write!(formatter, "the publication word at {at} is misaligned")
            }
            Self::PublicationOverlap { first, second } => {
                write!(
                    formatter,
                    "publication words at {first} and {second} overlap"
                )
            }
        }
    }
}

impl core::error::Error for SharedLayoutError {}

impl fmt::Display for CapacityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::NotAPowerOfTwo(value) => write!(formatter, "{value} is not a power of two"),
            Self::TooLarge(value) => {
                write!(formatter, "{value} entries is more than a ring may hold")
            }
        }
    }
}

impl core::error::Error for CapacityError {}

impl fmt::Display for PairError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::CompletionTooSmall {
                submission,
                completion,
            } => write!(
                formatter,
                "a completion queue of {completion} is less than twice a submission queue of {submission}"
            ),
        }
    }
}

impl core::error::Error for PairError {}
