#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

mod geometry;
mod message;
#[cfg(test)]
mod tests;

use core::fmt;

pub use geometry::{AREAS, Area, EVENTS, MESSAGE_BYTES, Part, REQUESTS, SESSION_BYTES, TEXT_BYTES};
pub use message::{CLAIM_BYTES, Claim, Event, Refusal, Request, Text};

// Bumped whenever a layout or a kind changes. Both greetings are these bytes and nothing else.
const VERSION: u32 = 1;
pub const GREETING: [u8; 4] = VERSION.to_le_bytes();

// What the other side sent is not of this version's form.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Malformed;

impl fmt::Display for Malformed {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("socket message of no known form")
    }
}

impl core::error::Error for Malformed {}
