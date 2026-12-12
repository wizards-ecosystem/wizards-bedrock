#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod calibrate;
pub mod command;

pub const CRYSTAL_HZ: u32 = 1_193_182;

// Set until the written count reaches the counting element, up to 838 ns after its last byte.
pub const STATUS_NULL_COUNT: u8 = 1 << 6;
const STATUS_OUTPUT: u8 = 1 << 7;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CountRefusal {
    Unloaded,
    Terminal,
}

pub const fn mode0_running_count(status: u8, count: u16) -> Result<u16, CountRefusal> {
    if status & STATUS_NULL_COUNT != 0 {
        return Err(CountRefusal::Unloaded);
    }
    if status & STATUS_OUTPUT != 0 {
        return Err(CountRefusal::Terminal);
    }
    Ok(count)
}
