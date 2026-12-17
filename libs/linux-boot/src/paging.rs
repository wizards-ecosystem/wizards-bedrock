use super::boot_params::{GDT_ADDRESS, MAX_RAM};
use super::{BOOT_PAGE_BYTES, Entry64, StagedBoot};

const PAGE: u64 = BOOT_PAGE_BYTES as u64;
const LARGE: u64 = 2 << 20;
const GIB: u64 = 1 << 30;
const DIRECTORIES: usize = MAX_RAM.div_ceil(GIB) as usize;
const FIRST_SMALL_TABLE: usize = 2 + DIRECTORIES;
const PRESENT_WRITE: u64 = 0x3;
const LARGE_LEAF: u64 = 1 << 7;

pub const IDENTITY_TABLE_PAGES: usize = FIRST_SMALL_TABLE + 3;
pub(super) const TABLES_END: u64 = Entry64::CR3 + IDENTITY_TABLE_PAGES as u64 * PAGE;

impl Entry64 {
    pub const CR3: u64 = GDT_ADDRESS as u64 + PAGE;
}

type Table = [u8; BOOT_PAGE_BYTES];

fn entry(table: &mut Table, slot: u64, value: u64) {
    let offset = (slot % 512) as usize * 8;
    table[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn link(index: usize) -> u64 {
    (Entry64::CR3 + index as u64 * PAGE) | PRESENT_WRITE
}

impl StagedBoot {
    pub fn write_identity_tables(
        &self,
        tables: &mut [[u8; BOOT_PAGE_BYTES]; IDENTITY_TABLE_PAGES],
    ) {
        for table in tables.iter_mut() {
            table.fill(0);
        }
        entry(&mut tables[0], 0, link(1));
        let first_kernel_band = self.kernel.reserved.start / LARGE;
        for run in self.identity_runs() {
            for address in run.bytes.step_by(run.page_bytes as usize) {
                let gib = address / GIB;
                let directory = 2 + gib as usize;
                entry(&mut tables[1], gib, link(directory));
                let band = address / LARGE;
                if run.page_bytes == LARGE {
                    entry(
                        &mut tables[directory],
                        band,
                        address | PRESENT_WRITE | LARGE_LEAF,
                    );
                } else {
                    let small = FIRST_SMALL_TABLE
                        + if band == 0 {
                            0
                        } else if band == first_kernel_band {
                            1
                        } else {
                            2
                        };
                    entry(&mut tables[directory], band, link(small));
                    entry(&mut tables[small], address / PAGE, address | PRESENT_WRITE);
                }
            }
        }
    }
}
