#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

mod congestion;
pub mod connection;
mod datagram;
mod interface;
pub mod isn;
mod listener;
mod neighbor;
mod queue;
pub mod ranges;
pub mod ring;
mod round_trip;
pub mod sequence;
pub mod stack;
mod storage;
mod table;
pub mod wire;

#[cfg(test)]
mod tests;
