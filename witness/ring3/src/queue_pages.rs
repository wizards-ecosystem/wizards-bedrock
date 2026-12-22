use native_abi::PAGE_BYTES;
use virtio::split::{self, Memory};
use witness_rt::Data;

// The pages of one queue, mapped writable from this address.
pub(super) struct QueuePages(pub(super) u64);

impl QueuePages {
    fn page(&self, index: usize) -> Data {
        Data::mapped(self.0 + (index * PAGE_BYTES) as u64)
    }
}

impl Memory for QueuePages {
    fn write(&mut self, page: usize, offset: usize, bytes: &[u8]) -> bool {
        self.page(page).write(offset, bytes);
        true
    }

    fn write_index(&mut self, page: usize, offset: usize, value: u16) -> bool {
        self.page(page).write_u16(offset, value);
        true
    }

    fn read_index(&self, page: usize) -> Option<u16> {
        Some(self.page(page).read_u16(split::RING_INDEX))
    }

    fn read(&self, page: usize, offset: usize, bytes: &mut [u8]) -> bool {
        self.page(page).read(offset, bytes);
        true
    }
}

impl e1000e::Memory for QueuePages {
    fn write(&mut self, page: usize, offset: usize, bytes: &[u8]) -> bool {
        self.page(page).write(offset, bytes);
        true
    }

    fn read(&self, page: usize, offset: usize, bytes: &mut [u8]) -> bool {
        self.page(page).read(offset, bytes);
        true
    }
}
