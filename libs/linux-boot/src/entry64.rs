use core::ops::Range;

use super::boot_params::GDT_ADDRESS;
use super::{BOOT_PAGE_BYTES, StagedBoot};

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

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct IdentityRun {
    pub bytes: Range<u64>,
    pub page_bytes: u64,
}

const PAGE: u64 = BOOT_PAGE_BYTES as u64;
const LARGE_PAGE: u64 = 2 << 20;

fn page_runs(bytes: Range<u64>) -> impl Iterator<Item = IdentityRun> {
    let start = bytes.start / PAGE * PAGE;
    let end = bytes.end.next_multiple_of(PAGE);
    let first = start.next_multiple_of(LARGE_PAGE);
    let last = end / LARGE_PAGE * LARGE_PAGE;
    let (interior_start, interior_end) = if first < last {
        (first, last)
    } else {
        (end, end)
    };
    [
        (start..interior_start, PAGE),
        (interior_start..interior_end, LARGE_PAGE),
        (interior_end..end, PAGE),
    ]
    .into_iter()
    .filter(|(bytes, _)| !bytes.is_empty())
    .map(|(bytes, page_bytes)| IdentityRun { bytes, page_bytes })
}

impl StagedBoot {
    pub fn entry64(&self) -> Entry64 {
        Entry64 {
            rip: self.kernel.entry,
            rsi: self.parameters.start,
        }
    }

    pub fn identity_runs(&self) -> impl Iterator<Item = IdentityRun> {
        let boot = self.parameters.start..super::paging::TABLES_END;
        [boot, self.kernel.reserved.clone()]
            .into_iter()
            .flat_map(page_runs)
    }
}
