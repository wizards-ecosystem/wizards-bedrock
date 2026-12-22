pub const BOOT_PAGE_BYTES: usize = 4096;
pub const IDENTITY_TABLE_PAGES: usize = 2 + DIRECTORIES;

pub(crate) const PAGE: u64 = BOOT_PAGE_BYTES as u64;
pub(crate) const LARGE_PAGE: u64 = 2 << 20;
pub(crate) const DIRECTORY_SPAN: u64 = 1 << 30;
pub(crate) const MAX_RAM: u64 = 3 * DIRECTORY_SPAN;
const DIRECTORIES: usize = MAX_RAM.div_ceil(DIRECTORY_SPAN) as usize;

pub(crate) const ZERO_PAGE: u64 = PAGE;
pub(crate) const COMMAND_PAGE: u64 = ZERO_PAGE + PAGE;
pub(crate) const GDT_PAGE: u64 = COMMAND_PAGE + PAGE;
pub(crate) const TABLES: u64 = GDT_PAGE + PAGE;
pub(crate) const SETUP_DATA_PAGE: u64 = TABLES + IDENTITY_TABLE_PAGES as u64 * PAGE;
pub(crate) const END: u64 = SETUP_DATA_PAGE + PAGE;
pub(crate) const LEGACY_HOLE: u64 = 0xa_0000;
pub(crate) const HIGH_MEMORY: u64 = 1 << 20;
