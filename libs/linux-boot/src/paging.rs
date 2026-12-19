use crate::layout::{
    BOOT_PAGE_BYTES, DIRECTORY_SPAN, IDENTITY_TABLE_PAGES, LARGE_PAGE, PAGE, TABLES,
};

const PRESENT: u64 = 1;
const WRITABLE: u64 = 1 << 1;
const PAGE_SIZE: u64 = 1 << 7;
const LINK: u64 = PRESENT | WRITABLE;
const LEAF: u64 = PRESENT | WRITABLE | PAGE_SIZE;
const ENTRY_BYTES: usize = size_of::<u64>();
const PDPT: usize = 1;
const FIRST_DIRECTORY: usize = 2;

type Table = [u8; BOOT_PAGE_BYTES];

fn table_address(index: usize) -> u64 {
    TABLES + index as u64 * PAGE
}

pub(crate) fn write_identity_tables(tables: &mut [Table; IDENTITY_TABLE_PAGES], end: u64) {
    let [pml4, pdpt, directories @ ..] = tables;
    pml4.fill(0);
    pdpt.fill(0);
    pml4[..ENTRY_BYTES].copy_from_slice(&(table_address(PDPT) | LINK).to_le_bytes());
    let pointers = pdpt.chunks_exact_mut(ENTRY_BYTES);
    for ((index, directory), pointer) in directories.iter_mut().enumerate().zip(pointers) {
        directory.fill(0);
        let start = index as u64 * DIRECTORY_SPAN;
        if start >= end {
            continue;
        }
        pointer.copy_from_slice(&(table_address(FIRST_DIRECTORY + index) | LINK).to_le_bytes());
        let leaves = (start..end.min(start + DIRECTORY_SPAN)).step_by(LARGE_PAGE as usize);
        for (entry, address) in directory.chunks_exact_mut(ENTRY_BYTES).zip(leaves) {
            entry.copy_from_slice(&(address | LEAF).to_le_bytes());
        }
    }
}
