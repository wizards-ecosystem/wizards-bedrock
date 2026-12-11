pub mod queue {
    use crate::split;

    pub const DEPTH: u16 = 4;
    pub const PAGES: usize = 2;
    pub const AVAILABLE: usize = DEPTH as usize * split::DESCRIPTOR_BYTES;
    pub const REQUEST: usize = AVAILABLE + 16;
    pub const DATA: usize = 64;
    pub const STATUS: usize = DATA + super::SECTOR_BYTES as usize;
    pub const COMPLETION_BYTES: u32 = super::SECTOR_BYTES + 1;
}

pub const READ_ONLY: u64 = 1 << 5;
pub const MULTIQUEUE: u64 = 1 << 12;
pub const NUM_QUEUES: u32 = 34;
pub const SECTOR_BYTES: u32 = 512;
pub const STATUS_OK: u8 = 0;
pub const REQUEST_BYTES: u32 = 16;

pub fn read_request(sector: u64) -> [u8; REQUEST_BYTES as usize] {
    const READ: u32 = 0;
    let mut request = [0; REQUEST_BYTES as usize];
    request[..4].copy_from_slice(&READ.to_le_bytes());
    request[8..].copy_from_slice(&sector.to_le_bytes());
    request
}
