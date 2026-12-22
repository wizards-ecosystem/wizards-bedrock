#![no_std]
#![forbid(unsafe_code)]
#![deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)]

pub mod buffers;
#[cfg_attr(verus_only, verifier::external)]
mod fmt;
pub mod frame;
pub mod queue;
pub mod request;

#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus_spec, verus_verify};

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Fault;

// What a read returns is whatever the guest put there, so nothing is promised of it.
#[verus_verify]
pub trait GuestMemory {
    #[verus_spec(
        requires
            address + into.len() <= u64::MAX,
        ensures
            final(into).len() == old(into).len(),
    )]
    fn read(&self, address: u64, into: &mut [u8]) -> Result<(), Fault>;

    #[verus_spec(
        requires
            address + bytes.len() <= u64::MAX,
    )]
    fn write(&mut self, address: u64, bytes: &[u8]) -> Result<(), Fault>;
}
