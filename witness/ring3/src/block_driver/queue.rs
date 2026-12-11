use native_abi::PAGE_BYTES;
use native_abi::ring::{Opcode, Submission};
use virtio::block::queue::{self, Batch, Memory, PAIRS, REQUESTS, Slot, verify_batch};
use virtio::{block, split};
use witness_rt::Data;

use crate::boot_program::{Failure, Session};

pub(super) use virtio::block::queue::Operation;

const INTERRUPT_TIMEOUT_NS: u64 = 1_000_000_000;
pub(super) const SECTOR_BYTES: usize = block::SECTOR_BYTES as usize;

pub(super) struct Queue {
    queue: queue::Queue,
    generation: u64,
    shard: u32,
}

#[derive(Clone, Copy)]
pub(super) struct Posted {
    sequence: u64,
    batch: Batch,
}

impl Queue {
    pub(super) fn bind(
        session: &mut Session,
        generation: u64,
        shard: usize,
    ) -> Result<Self, Failure> {
        let mut addresses = [[0; 2]; PAIRS];
        for (pair, slot) in addresses.iter_mut().enumerate() {
            let address = session.submit(Submission {
                length: shard as u32,
                offset: pair as u64,
                ..Submission::simple(Opcode::VirtioBlockQueue, 0, generation)
            })?;
            *slot = [address.value, address.extra];
        }
        Ok(Self {
            queue: queue::Queue::new(addresses),
            generation,
            shard: shard as u32,
        })
    }

    pub(super) fn submit(
        &mut self,
        session: &mut Session,
        operations: &[Operation<'_>],
        interrupt: bool,
    ) -> Result<Posted, Failure> {
        let batch = self
            .queue
            .submit(&mut Pages(self.shard as usize), operations, interrupt)
            .ok_or(Failure::Child)?;
        let sequence = session
            .submit(Submission {
                length: self.shard,
                ..Submission::simple(Opcode::VirtioBlockNotify, 0, self.generation)
            })?
            .value;
        Ok(Posted { sequence, batch })
    }

    pub(super) fn complete(
        &mut self,
        session: &mut Session,
        posted: Posted,
    ) -> Result<(), Failure> {
        let uptime = Submission::simple(Opcode::Uptime, 0, 0);
        let deadline = session
            .submit(uptime)?
            .value
            .saturating_add(INTERRUPT_TIMEOUT_NS);
        let memory = Pages(self.shard as usize);
        let mut sequence = posted.sequence;
        while !self
            .queue
            .poll(&memory, posted.batch)
            .ok_or(Failure::Child)?
        {
            let remaining = deadline.saturating_sub(session.submit(uptime)?.value);
            if remaining == 0 {
                return Err(Failure::Child);
            }
            sequence = session
                .submit(Submission {
                    second: sequence,
                    offset: remaining,
                    length: self.shard,
                    ..Submission::simple(Opcode::VirtioBlockInterrupt, 0, self.generation)
                })?
                .value;
        }
        Ok(())
    }

    pub(super) fn read_data(
        &self,
        posted: Posted,
        member: usize,
        expected: &[u8; SECTOR_BYTES],
    ) -> Result<(), Failure> {
        let slot = posted.batch.read_slot(member).ok_or(Failure::Child)?;
        verify_data(self.shard as usize, slot, expected)
    }
}

pub(super) fn verify_read_batch(shard: usize) -> Result<(), Failure> {
    let memory = Pages(shard);
    if memory.read_index() != Some(REQUESTS as u16) {
        return Err(Failure::Child);
    }
    if !verify_batch(0, REQUESTS as u16, u32::MAX, |offset, bytes| {
        memory.read(1, offset, bytes)
    }) {
        return Err(Failure::Child);
    }
    for index in 0..REQUESTS as u16 {
        verify_data(shard, Slot::at(index), &[0; SECTOR_BYTES])?;
    }
    Ok(())
}

fn verify_data(shard: usize, slot: Slot, expected: &[u8; SECTOR_BYTES]) -> Result<(), Failure> {
    let (pair, offset) = slot.payload();
    let mut data = [0; SECTOR_BYTES];
    Pages(shard).page(pair * 2 + 1).read(offset, &mut data);
    (data == *expected).then_some(()).ok_or(Failure::Child)
}

struct Pages(usize);

impl Pages {
    fn page(&self, index: usize) -> Data {
        Data::mapped(super::queue_base(self.0) + (index * PAGE_BYTES) as u64)
    }
}

impl Memory for Pages {
    fn write(&mut self, page: usize, offset: usize, bytes: &[u8]) -> bool {
        self.page(page).write(offset, bytes);
        true
    }

    fn write_index(&mut self, offset: usize, value: u16) -> bool {
        self.page(0).write_u16(offset, value);
        true
    }

    fn read_index(&self) -> Option<u16> {
        Some(self.page(1).read_u16(split::RING_INDEX))
    }

    fn read(&self, page: usize, offset: usize, bytes: &mut [u8]) -> bool {
        self.page(page).read(offset, bytes);
        true
    }
}
