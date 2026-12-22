#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

mod arbiter;
mod fmt;
mod member;
#[cfg(test)]
mod tests;
pub mod wire;

pub use arbiter::{Arbiter, Ask, Grant, Identity};
pub use member::{Acknowledgement, Member, Pair, Pairing, Role, Was};
