#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod control;
// Verus cannot check the closure that asks the processor, or the types these two borrow.
#[cfg_attr(verus_only, verifier::external)]
pub mod cpuid;
pub mod device;
#[cfg_attr(verus_only, verifier::external)]
pub mod event;
pub mod injection;
pub mod msr;
pub mod nested;
pub mod proof;

#[cfg(test)]
mod tests;
