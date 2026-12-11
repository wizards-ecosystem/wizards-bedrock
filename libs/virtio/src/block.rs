pub const READ_ONLY: u64 = 1 << 5;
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
