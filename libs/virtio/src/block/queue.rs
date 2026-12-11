use core::sync::atomic::{Ordering, fence};

use crate::split::{self, DESCRIPTOR_BYTES, USED_ELEMENT_BYTES};

use super::{REQUEST_BYTES, Request, SECTOR_BYTES, STATUS_OK};

pub const DEPTH: u16 = 128;
pub const REQUESTS: usize = 32;
pub const PAIRS: usize = 1 + REQUESTS.div_ceil(SECTORS_PER_PAGE);
pub const PAGES: usize = PAIRS * 2;
pub const AVAILABLE: usize = DEPTH as usize * DESCRIPTOR_BYTES;

pub trait Memory {
    fn write(&mut self, page: usize, offset: usize, bytes: &[u8]) -> bool;
    fn write_index(&mut self, offset: usize, value: u16) -> bool;
    fn read_index(&self) -> Option<u16>;
    fn read(&self, page: usize, offset: usize, bytes: &mut [u8]) -> bool;
}

#[derive(Clone, Copy, Debug)]
pub enum Operation<'data> {
    Read(u64),
    Write(u64, &'data [u8; SECTOR_BYTES as usize]),
    Flush,
}

#[derive(Clone, Copy, Debug)]
pub struct Batch {
    first: u16,
    count: u16,
    reads: u32,
}

impl Batch {
    pub fn read_slot(self, member: usize) -> Option<Slot> {
        (member < usize::from(self.count) && self.reads & (1 << member) != 0)
            .then(|| Slot::at(self.first.wrapping_add(member as u16)))
    }
}

#[derive(Debug)]
pub struct Queue {
    addresses: [[u64; 2]; PAIRS],
    submitted: u16,
    completed: u16,
}

impl Queue {
    pub const fn new(addresses: [[u64; 2]; PAIRS]) -> Self {
        Self {
            addresses,
            submitted: 0,
            completed: 0,
        }
    }

    #[must_use]
    pub fn submit(
        &mut self,
        memory: &mut impl Memory,
        operations: &[Operation<'_>],
        interrupt: bool,
    ) -> Option<Batch> {
        if self.completed != self.submitted || !(1..=REQUESTS).contains(&operations.len()) {
            return None;
        }
        let mut batch = Batch {
            first: self.submitted,
            count: operations.len() as u16,
            reads: 0,
        };
        for (member, operation) in operations.iter().copied().enumerate() {
            let index = batch.first.wrapping_add(member as u16);
            let slot = Slot::at(index);
            let (pair, offset) = slot.payload();
            let (request, payload) = match operation {
                Operation::Read(sector) => {
                    if !memory.write(pair * 2 + 1, offset, &[0xa5; SECTOR_BYTES as usize]) {
                        return None;
                    }
                    batch.reads |= 1 << member;
                    (
                        Request::Read(sector),
                        Some((self.addresses[pair][1] + offset as u64, true)),
                    )
                }
                Operation::Write(sector, bytes) => {
                    if !memory.write(pair * 2, offset, bytes) {
                        return None;
                    }
                    (
                        Request::Write(sector),
                        Some((self.addresses[pair][0] + offset as u64, false)),
                    )
                }
                Operation::Flush => (Request::Flush, None),
            };
            let descriptors = slot.descriptors(self.addresses[0], payload);
            if !memory.write(0, slot.header(), &request.encode())
                || !memory.write(1, slot.status(), &[u8::MAX])
                || !memory.write(0, slot.descriptors_at(), descriptors.as_flattened())
                || !memory.write_index(available_entry(index), slot.head())
            {
                return None;
            }
        }
        if !memory.write_index(AVAILABLE, if interrupt { 0 } else { split::NO_INTERRUPT }) {
            return None;
        }
        let end = batch.first.wrapping_add(batch.count);
        fence(Ordering::Release);
        if !memory.write_index(AVAILABLE + split::RING_INDEX, end) {
            return None;
        }
        self.submitted = end;
        Some(batch)
    }

    #[must_use]
    pub fn poll(&mut self, memory: &impl Memory, batch: Batch) -> Option<bool> {
        if batch.first != self.completed || batch.first.wrapping_add(batch.count) != self.submitted
        {
            return None;
        }
        let used = memory.read_index()?;
        if used == self.submitted {
            if !verify_batch(batch.first, batch.count, batch.reads, |offset, bytes| {
                memory.read(1, offset, bytes)
            }) {
                return None;
            }
            self.completed = used;
            Some(true)
        } else if used.wrapping_sub(batch.first) <= batch.count {
            Some(false)
        } else {
            None
        }
    }
}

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

pub fn verify_data(
    memory: &impl Memory,
    slot: Slot,
    expected: &[u8; SECTOR_BYTES as usize],
) -> bool {
    let (pair, offset) = slot.payload();
    let mut data = [0; SECTOR_BYTES as usize];
    memory.read(pair * 2 + 1, offset, &mut data) && data == *expected
}
