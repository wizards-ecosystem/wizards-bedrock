pub mod queue {
    use crate::split;

    pub const DEPTH: u16 = 128;
    pub const REQUESTS: usize = 32;
    pub const SECTORS_PER_PAGE: usize = 4096 / super::SECTOR_BYTES as usize;
    pub const PAIRS: usize = 1 + REQUESTS.div_ceil(SECTORS_PER_PAGE);
    pub const PAGES: usize = PAIRS * 2;
    pub const AVAILABLE: usize = DEPTH as usize * split::DESCRIPTOR_BYTES;
    pub const REQUEST: usize =
        (AVAILABLE + split::RING_ELEMENTS + (DEPTH as usize + 1) * size_of::<u16>())
            .next_multiple_of(super::REQUEST_BYTES as usize);
    pub const STATUS: usize =
        split::RING_ELEMENTS + DEPTH as usize * split::USED_ELEMENT_BYTES + size_of::<u16>();
    pub const DESCRIPTORS_PER_REQUEST: usize = 3;
    pub const COMPLETION_BYTES: u32 = super::SECTOR_BYTES + 1;

    pub const fn payload(slot: usize) -> (usize, usize) {
        (
            1 + slot / SECTORS_PER_PAGE,
            slot % SECTORS_PER_PAGE * super::SECTOR_BYTES as usize,
        )
    }
}

pub const READ_ONLY: u64 = 1 << 5;
pub const FLUSH: u64 = 1 << 9;
pub const MULTIQUEUE: u64 = 1 << 12;
pub const NUM_QUEUES: u32 = 34;
pub const SECTOR_BYTES: u32 = 512;
pub const STATUS_OK: u8 = 0;
pub const REQUEST_BYTES: u32 = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    Read(u64),
    Write(u64),
    Flush,
}

impl Request {
    pub fn encode(self) -> [u8; REQUEST_BYTES as usize] {
        let (kind, sector): (u32, u64) = match self {
            Self::Read(sector) => (0, sector),
            Self::Write(sector) => (1, sector),
            Self::Flush => (4, 0),
        };
        let mut request = [0; REQUEST_BYTES as usize];
        request[..4].copy_from_slice(&kind.to_le_bytes());
        request[8..].copy_from_slice(&sector.to_le_bytes());
        request
    }
}
