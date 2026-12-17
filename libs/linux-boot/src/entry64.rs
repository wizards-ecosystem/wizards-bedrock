use super::StagedBoot;
use super::boot_params::GDT_ADDRESS;

const FLAT_CODE64: u64 = 0x00af_9b00_0000_ffff;
const FLAT_DATA: u64 = 0x00cf_9300_0000_ffff;
const GDT: [[u8; 8]; 4] = [
    [0; 8],
    [0; 8],
    FLAT_CODE64.to_le_bytes(),
    FLAT_DATA.to_le_bytes(),
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Entry64 {
    pub rip: u64,
    pub rsi: u64,
}

impl Entry64 {
    pub const CS: u16 = 0x10;
    pub const DATA_SELECTOR: u16 = 0x18;
    pub const RFLAGS: u64 = 2;
    pub const GDTR_BASE: u64 = GDT_ADDRESS as u64;
    pub const GDTR_LIMIT: u16 = (core::mem::size_of_val(&GDT) - 1) as u16;

    pub fn gdt_bytes() -> &'static [u8] {
        GDT.as_flattened()
    }
}

impl StagedBoot {
    pub fn entry64(&self) -> Entry64 {
        Entry64 {
            rip: self.kernel.entry,
            rsi: self.parameters.start,
        }
    }
}
