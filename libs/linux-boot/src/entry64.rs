use crate::layout::{GDT_PAGE, TABLES};

const DESCRIPTOR_BYTES: u16 = size_of::<u64>() as u16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry64 {
    pub rip: u64,
    pub rsi: u64,
}

impl Entry64 {
    pub const CS: u16 = 0x10;
    pub const DATA_SELECTOR: u16 = 0x18;
    pub const CODE_DESCRIPTOR: u64 = 0x00af_9b00_0000_ffff;
    pub const DATA_DESCRIPTOR: u64 = 0x00cf_9300_0000_ffff;
    pub const GDTR_BASE: u64 = GDT_PAGE;
    pub const GDTR_LIMIT: u16 = Self::DATA_SELECTOR + DESCRIPTOR_BYTES - 1;
    pub const CR3: u64 = TABLES;
    pub const RFLAGS: u64 = 1 << 1;
}
