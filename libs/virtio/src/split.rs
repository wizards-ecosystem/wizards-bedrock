pub const DESCRIPTOR_BYTES: usize = 16;
pub const RING_INDEX: usize = 2;
pub const RING_ELEMENTS: usize = 4;
pub const USED_ELEMENT_BYTES: usize = 8;
pub const NO_INTERRUPT: u16 = 1;

pub fn descriptor(
    address: u64,
    bytes: u32,
    device_writes: bool,
    next: Option<u16>,
) -> [u8; DESCRIPTOR_BYTES] {
    const NEXT: u16 = 1;
    const WRITE: u16 = 2;
    let flags = if device_writes { WRITE } else { 0 } | if next.is_some() { NEXT } else { 0 };
    let mut descriptor = [0; DESCRIPTOR_BYTES];
    descriptor[..8].copy_from_slice(&address.to_le_bytes());
    descriptor[8..12].copy_from_slice(&bytes.to_le_bytes());
    descriptor[12..14].copy_from_slice(&flags.to_le_bytes());
    descriptor[14..].copy_from_slice(&next.unwrap_or(0).to_le_bytes());
    descriptor
}

pub trait Memory {
    fn write(&mut self, page: usize, offset: usize, bytes: &[u8]) -> bool;
    fn write_index(&mut self, page: usize, offset: usize, value: u16) -> bool;
    fn read_index(&self, page: usize) -> Option<u16>;
    fn read(&self, page: usize, offset: usize, bytes: &mut [u8]) -> bool;
}
