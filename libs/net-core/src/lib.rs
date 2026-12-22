#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

mod congestion;
pub mod connection;
pub mod isn;
pub mod ranges;
pub mod ring;
mod round_trip;
pub mod sequence;
pub mod wire;

#[cfg(test)]
mod tests;
