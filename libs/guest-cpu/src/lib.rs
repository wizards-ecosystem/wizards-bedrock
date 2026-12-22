#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod control;
pub mod cpuid;
pub mod event;
pub mod msr;
pub mod nested;

#[cfg(test)]
mod tests;
