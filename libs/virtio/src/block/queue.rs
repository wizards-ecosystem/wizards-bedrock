use core::sync::atomic::{Ordering, fence};

use crate::split::{self, DESCRIPTOR_BYTES, USED_ELEMENT_BYTES};

use super::{REQUEST_BYTES, SECTOR_BYTES, STATUS_OK};

pub const DEPTH: u16 = 128;
pub const REQUESTS: usize = 32;
pub const PAIRS: usize = 1 + REQUESTS.div_ceil(SECTORS_PER_PAGE);
pub const PAGES: usize = PAIRS * 2;
pub const AVAILABLE: usize = DEPTH as usize * DESCRIPTOR_BYTES;

const SECTORS_PER_PAGE: usize = 4096 / SECTOR_BYTES as usize;
const REQUEST: usize = (AVAILABLE + split::RING_ELEMENTS + (DEPTH as usize + 1) * size_of::<u16>())
    .next_multiple_of(REQUEST_BYTES as usize);
const STATUS: usize = split::RING_ELEMENTS + DEPTH as usize * USED_ELEMENT_BYTES + size_of::<u16>();
const DESCRIPTORS_PER_REQUEST: usize = 3;

pub const fn available_entry(index: u16) -> usize {
    AVAILABLE + split::RING_ELEMENTS + (index % DEPTH) as usize * size_of::<u16>()
}

const fn used_entry(index: u16) -> usize {
    split::RING_ELEMENTS + (index % DEPTH) as usize * USED_ELEMENT_BYTES
}

#[derive(Clone, Copy, Debug)]
pub struct Slot(usize);

impl Slot {
    pub const fn at(index: u16) -> Self {
        Self(index as usize % REQUESTS)
    }

    pub const fn header(self) -> usize {
        REQUEST + self.0 * REQUEST_BYTES as usize
    }

    pub const fn status(self) -> usize {
        STATUS + self.0
    }

    pub const fn payload(self) -> (usize, usize) {
        (
            1 + self.0 / SECTORS_PER_PAGE,
            self.0 % SECTORS_PER_PAGE * SECTOR_BYTES as usize,
        )
    }

    pub const fn head(self) -> u16 {
        (self.0 * DESCRIPTORS_PER_REQUEST) as u16
    }

    pub const fn descriptors_at(self) -> usize {
        self.head() as usize * DESCRIPTOR_BYTES
    }

    pub fn descriptors(
        self,
        [outbound, inbound]: [u64; 2],
        payload: Option<(u64, bool)>,
    ) -> [[u8; DESCRIPTOR_BYTES]; DESCRIPTORS_PER_REQUEST] {
        let head = self.head();
        let header = split::descriptor(
            outbound + self.header() as u64,
            REQUEST_BYTES,
            false,
            Some(head + 1),
        );
        let status = split::descriptor(inbound + self.status() as u64, 1, true, None);
        match payload {
            Some((address, write)) => [
                header,
                split::descriptor(address, SECTOR_BYTES, write, Some(head + 2)),
                status,
            ],
            None => [header, status, [0; DESCRIPTOR_BYTES]],
        }
    }
}

pub fn verify_batch(
    first: u16,
    count: u16,
    reads: u32,
    mut read: impl FnMut(usize, &mut [u8]) -> bool,
) -> bool {
    if !(1..=REQUESTS).contains(&usize::from(count)) {
        return false;
    }
    fence(Ordering::Acquire);
    let first_slot = Slot::at(first).0;
    let mut seen = 0;
    for offset in 0..count {
        let mut element = [0; USED_ELEMENT_BYTES];
        if !read(used_entry(first.wrapping_add(offset)), &mut element) {
            return false;
        }
        let [a, b, c, d, e, f, g, h] = element;
        let head = u32::from_le_bytes([a, b, c, d]) as usize;
        let slot = Slot(head / DESCRIPTORS_PER_REQUEST);
        if !head.is_multiple_of(DESCRIPTORS_PER_REQUEST) || slot.0 >= REQUESTS {
            return false;
        }
        let member = (slot.0 + REQUESTS - first_slot) % REQUESTS;
        if member >= usize::from(count) {
            return false;
        }
        let bit = 1 << member;
        let bytes = if reads & bit != 0 {
            SECTOR_BYTES + 1
        } else {
            1
        };
        let mut status = [u8::MAX];
        if seen & bit != 0
            || u32::from_le_bytes([e, f, g, h]) != bytes
            || !read(slot.status(), &mut status)
            || status != [STATUS_OK]
        {
            return false;
        }
        seen |= bit;
    }
    true
}
