#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

// The keyed hash. The proof takes what it says of a tag as given.
#[cfg_attr(verus_only, verifier::external)]
mod keyed;
pub mod wire;

pub use keyed::{KEY_BYTES, Key, SIGNED_BYTES, Verifier};
