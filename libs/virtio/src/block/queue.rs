use core::sync::atomic::{Ordering, fence};

use virtio_queue::{BLOCK_CHAIN, Kind, SLOTS, Used, published};

use crate::split::{self, DESCRIPTOR_BYTES, Memory, USED_ELEMENT_BYTES};

use super::{REQUEST_BYTES, Request, SECTOR_BYTES};

pub const DEPTH: u16 = 128;
pub const REQUESTS: usize = SLOTS as usize;
pub const PAIRS: usize = 1 + REQUESTS.div_ceil(SECTORS_PER_PAGE);
pub const PAGES: usize = PAIRS * 2;
pub const AVAILABLE: usize = DEPTH as usize * DESCRIPTOR_BYTES;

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
                || !memory.write_index(0, available_entry(index), slot.head())
            {
                return None;
            }
        }
        let end = batch.first.wrapping_add(batch.count);
        let event = if interrupt { end.wrapping_sub(1) } else { end };
        if !memory.write_index(0, AVAILABLE, 0) || !memory.write_index(0, USED_EVENT, event) {
            return None;
        }
        fence(Ordering::Release);
        if !memory.write_index(0, AVAILABLE + split::RING_INDEX, end) {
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
        let used = memory.read_index(1)?;
        if !published(batch.first, batch.count, used)? {
            return Some(false);
        }
        if !verify_batch(batch.first, batch.count, batch.reads, |offset, bytes| {
            memory.read(1, offset, bytes)
        }) {
            return None;
        }
        self.completed = used;
        Some(true)
    }
}

const SECTORS_PER_PAGE: usize = 4096 / SECTOR_BYTES as usize;
const USED_EVENT: usize = AVAILABLE + split::RING_ELEMENTS + DEPTH as usize * size_of::<u16>();
const REQUEST: usize = (USED_EVENT + size_of::<u16>()).next_multiple_of(REQUEST_BYTES as usize);
const STATUS: usize = split::RING_ELEMENTS + DEPTH as usize * USED_ELEMENT_BYTES + size_of::<u16>();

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
        (self.0 * BLOCK_CHAIN) as u16
    }

    pub const fn descriptors_at(self) -> usize {
        self.head() as usize * DESCRIPTOR_BYTES
    }

    pub fn descriptors(
        self,
        [outbound, inbound]: [u64; 2],
        payload: Option<(u64, bool)>,
    ) -> [[u8; DESCRIPTOR_BYTES]; BLOCK_CHAIN] {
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
    if !(1..=SLOTS).contains(&count) {
        return false;
    }
    let mut status = [u8::MAX; REQUESTS];
    let start = if count == SLOTS { 0 } else { Slot::at(first).0 };
    let end = (start + usize::from(count)).min(REQUESTS);
    let wrapped = usize::from(count) - (end - start);
    fence(Ordering::Acquire);
    if !read(STATUS + start, &mut status[start..end])
        || (wrapped != 0 && !read(STATUS, &mut status[..wrapped]))
    {
        return false;
    }
    let kind = Kind::Block {
        reads,
        status: &status,
    };
    let Some(mut batch) = Used::new(first, count, kind) else {
        return false;
    };
    for offset in 0..batch.count() {
        let mut element = [0; USED_ELEMENT_BYTES];
        if !read(used_entry(first.wrapping_add(offset)), &mut element)
            || batch.accept(element).is_none()
        {
            return false;
        }
    }
    batch.complete()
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
