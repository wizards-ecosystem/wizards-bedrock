use core::sync::atomic::{Ordering, fence};

use native_abi::PAGE_BYTES;
use native_abi::ring::{Opcode, Submission};
use virtio::block::queue::{AVAILABLE, PAIRS, REQUESTS, Slot, available_entry, verify_batch};
use virtio::{block, split};
use witness_rt::Data;

use crate::boot_program::{Failure, Session};

const INTERRUPT_TIMEOUT_NS: u64 = 1_000_000_000;
pub(super) const SECTOR_BYTES: usize = block::SECTOR_BYTES as usize;

#[derive(Clone, Copy)]
pub(super) enum Operation<'data> {
    Read(u64),
    Write(u64, &'data [u8; SECTOR_BYTES]),
    Flush,
}

pub(super) struct Queue {
    addresses: [[u64; 2]; PAIRS],
    generation: u64,
    shard: u32,
    submitted: u16,
    completed: u16,
}

#[derive(Clone, Copy)]
pub(super) struct Posted {
    sequence: u64,
    first: u16,
    reads: u32,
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
            addresses,
            generation,
            shard: shard as u32,
            submitted: 0,
            completed: 0,
        })
    }

    pub(super) fn submit(
        &mut self,
        session: &mut Session,
        operations: &[Operation<'_>],
        interrupt: bool,
    ) -> Result<Posted, Failure> {
        if self.completed != self.submitted || !(1..=REQUESTS).contains(&operations.len()) {
            return Err(Failure::Child);
        }
        let shard = self.shard as usize;
        let [mut outbound, mut inbound] = pages(shard, 0);
        let first = self.submitted;
        let mut reads = 0;
        for (member, operation) in operations.iter().copied().enumerate() {
            let slot = Slot::at(self.submitted);
            let (pair, data_offset) = slot.payload();
            let (request, data) = match operation {
                Operation::Read(sector) => {
                    pages(shard, pair)[1].write(data_offset, &[0xa5; SECTOR_BYTES]);
                    reads |= 1 << member;
                    (
                        block::Request::Read(sector),
                        Some((self.addresses[pair][1] + data_offset as u64, true)),
                    )
                }
                Operation::Write(sector, data) => {
                    pages(shard, pair)[0].write(data_offset, data);
                    (
                        block::Request::Write(sector),
                        Some((self.addresses[pair][0] + data_offset as u64, false)),
                    )
                }
                Operation::Flush => (block::Request::Flush, None),
            };
            outbound.write(slot.header(), &request.encode());
            inbound.write(slot.status(), &[u8::MAX]);
            outbound.write(
                slot.descriptors_at(),
                slot.descriptors(self.addresses[0], data).as_flattened(),
            );
            outbound.write_u16(available_entry(self.submitted), slot.head());
            self.submitted = self.submitted.wrapping_add(1);
        }
        outbound.write_u16(AVAILABLE, if interrupt { 0 } else { split::NO_INTERRUPT });
        fence(Ordering::Release);
        outbound.write_u16(AVAILABLE + split::RING_INDEX, self.submitted);
        let sequence = session
            .submit(Submission {
                length: self.shard,
                ..Submission::simple(Opcode::VirtioBlockNotify, 0, self.generation)
            })?
            .value;
        Ok(Posted {
            sequence,
            first,
            reads,
        })
    }

    pub(super) fn complete(
        &mut self,
        session: &mut Session,
        posted: Posted,
    ) -> Result<(), Failure> {
        if posted.first != self.completed || self.completed == self.submitted {
            return Err(Failure::Child);
        }
        let uptime = Submission::simple(Opcode::Uptime, 0, 0);
        let deadline = session
            .submit(uptime)?
            .value
            .saturating_add(INTERRUPT_TIMEOUT_NS);
        let [_, inbound] = pages(self.shard as usize, 0);
        let mut sequence = posted.sequence;
        let count = self.submitted.wrapping_sub(posted.first);
        loop {
            let used = inbound.read_u16(split::RING_INDEX);
            if used == self.submitted {
                verify_completions(&inbound, posted.first, count, posted.reads)?;
                self.completed = used;
                return Ok(());
            }
            if used.wrapping_sub(posted.first) > count {
                return Err(Failure::Child);
            }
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
    }

    pub(super) fn read_data(
        &self,
        posted: Posted,
        member: usize,
        expected: &[u8; SECTOR_BYTES],
    ) -> Result<(), Failure> {
        let slot = Slot::at(posted.first.wrapping_add(member as u16));
        verify_data(self.shard as usize, slot, expected)
    }
}

pub(super) fn verify_read_batch(shard: usize) -> Result<(), Failure> {
    let [_, inbound] = pages(shard, 0);
    if inbound.read_u16(split::RING_INDEX) != REQUESTS as u16 {
        return Err(Failure::Child);
    }
    verify_completions(&inbound, 0, REQUESTS as u16, u32::MAX)?;
    for index in 0..REQUESTS as u16 {
        verify_data(shard, Slot::at(index), &[0; SECTOR_BYTES])?;
    }
    Ok(())
}

fn verify_completions(inbound: &Data, first: u16, count: u16, reads: u32) -> Result<(), Failure> {
    verify_batch(first, count, reads, |offset, bytes| {
        inbound.read(offset, bytes);
        true
    })
    .then_some(())
    .ok_or(Failure::Child)
}

fn verify_data(shard: usize, slot: Slot, expected: &[u8; SECTOR_BYTES]) -> Result<(), Failure> {
    let (pair, offset) = slot.payload();
    let mut data = [0; SECTOR_BYTES];
    pages(shard, pair)[1].read(offset, &mut data);
    (data == *expected).then_some(()).ok_or(Failure::Child)
}

fn pages(shard: usize, pair: usize) -> [Data; 2] {
    let outbound = super::queue_base(shard) + (pair * 2 * PAGE_BYTES) as u64;
    [
        Data::mapped(outbound),
        Data::mapped(outbound + PAGE_BYTES as u64),
    ]
}
