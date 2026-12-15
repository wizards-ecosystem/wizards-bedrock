pub mod queue;

pub use virtio_queue::SECTOR_BYTES;

pub const READ_ONLY: u64 = 1 << 5;
pub const FLUSH: u64 = 1 << 9;
pub const MULTIQUEUE: u64 = 1 << 12;
pub const NUM_QUEUES: u32 = 34;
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
