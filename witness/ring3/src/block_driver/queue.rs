use core::sync::atomic::{Ordering, fence};

use native_abi::ring::{Opcode, Submission};
use virtio::block::queue::{AVAILABLE, DATA, DEPTH, REQUEST, STATUS};
use virtio::{block, split};
use witness_rt::Data;

use crate::boot_program::{Failure, Session};

const WRITE_DATA: usize = REQUEST + block::REQUEST_BYTES as usize;
const INTERRUPT_TIMEOUT_NS: u64 = 1_000_000_000;
pub(super) const SECTOR_BYTES: usize = block::SECTOR_BYTES as usize;

pub(super) enum Operation<'data> {
    Read(u64),
    Write(u64, &'data [u8; SECTOR_BYTES]),
    Flush,
}

pub(super) struct Queue {
    outbound: Data,
    inbound: Data,
    addresses: [u64; 2],
    generation: u64,
    shard: u32,
    next: u16,
}

pub(super) struct Posted {
    sequence: u64,
    bytes: u32,
}

impl Queue {
    pub(super) fn bind(
        session: &mut Session,
        generation: u64,
        shard: usize,
    ) -> Result<Self, Failure> {
        let address = session.submit(Submission {
            length: shard as u32,
            ..Submission::simple(Opcode::VirtioBlockQueue, 0, generation)
        })?;
        Ok(Self {
            outbound: Data::mapped(super::queue_base(shard)),
            inbound: super::inbound(shard),
            addresses: [address.value, address.extra],
            generation,
            shard: shard as u32,
            next: 0,
        })
    }

    pub(super) fn submit(
        &mut self,
        session: &mut Session,
        operation: Operation<'_>,
        interrupt: bool,
    ) -> Result<Posted, Failure> {
        let [outbound, inbound] = self.addresses;
        let (request, data) = match operation {
            Operation::Read(sector) => {
                self.inbound.write(DATA, &[0xa5; SECTOR_BYTES]);
                (
                    block::Request::Read(sector),
                    Some((inbound + DATA as u64, true)),
                )
            }
            Operation::Write(sector, data) => {
                self.outbound.write(WRITE_DATA, data);
                (
                    block::Request::Write(sector),
                    Some((outbound + WRITE_DATA as u64, false)),
                )
            }
            Operation::Flush => (block::Request::Flush, None),
        };
        self.outbound.write(REQUEST, &request.encode());
        self.inbound.write(STATUS, &[u8::MAX]);
        self.outbound.write(
            0,
            &split::descriptor(
                outbound + REQUEST as u64,
                block::REQUEST_BYTES,
                false,
                Some(1),
            ),
        );
        let mut status_index = 1;
        let mut bytes = 1;
        if let Some((address, device_writes)) = data {
            self.outbound.write(
                split::DESCRIPTOR_BYTES,
                &split::descriptor(address, block::SECTOR_BYTES, device_writes, Some(2)),
            );
            status_index = 2;
            if device_writes {
                bytes += block::SECTOR_BYTES;
            }
        }
        self.outbound.write(
            status_index * split::DESCRIPTOR_BYTES,
            &split::descriptor(inbound + STATUS as u64, 1, true, None),
        );
        let entry = AVAILABLE + split::RING_ELEMENTS + usize::from(self.next % DEPTH) * 2;
        self.outbound.write_u16(entry, 0);
        self.outbound
            .write_u16(AVAILABLE, if interrupt { 0 } else { split::NO_INTERRUPT });
        self.next = self.next.wrapping_add(1);
        fence(Ordering::Release);
        self.outbound
            .write_u16(AVAILABLE + split::RING_INDEX, self.next);
        let sequence = session
            .submit(Submission {
                length: self.shard,
                ..Submission::simple(Opcode::VirtioBlockNotify, 0, self.generation)
            })?
            .value;
        Ok(Posted { sequence, bytes })
    }

    pub(super) fn complete(&self, session: &mut Session, posted: Posted) -> Result<(), Failure> {
        let uptime = Submission::simple(Opcode::Uptime, 0, 0);
        let deadline = session
            .submit(uptime)?
            .value
            .saturating_add(INTERRUPT_TIMEOUT_NS);
        let mut sequence = posted.sequence;
        loop {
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
            let used = self.inbound.read_u16(split::RING_INDEX);
            if used == self.next {
                return verify_completion(&self.inbound, used, posted.bytes);
            }
            if used != self.next.wrapping_sub(1) {
                return Err(Failure::Child);
            }
        }
    }

    pub(super) fn read_data(&self, expected: &[u8; SECTOR_BYTES]) -> Result<(), Failure> {
        verify_data(&self.inbound, expected)
    }
}

pub(super) fn verify_completion(inbound: &Data, used: u16, bytes: u32) -> Result<(), Failure> {
    if inbound.read_u16(split::RING_INDEX) != used {
        return Err(Failure::Child);
    }
    fence(Ordering::Acquire);
    let index = usize::from(used.wrapping_sub(1) % DEPTH);
    let offset = split::RING_ELEMENTS + index * split::USED_ELEMENT_BYTES;
    let mut element = [0; split::USED_ELEMENT_BYTES];
    let mut status = [u8::MAX];
    inbound.read(offset, &mut element);
    inbound.read(STATUS, &mut status);
    let [a, b, c, d, e, f, g, h] = element;
    if u32::from_le_bytes([a, b, c, d]) != 0
        || u32::from_le_bytes([e, f, g, h]) != bytes
        || status != [block::STATUS_OK]
    {
        return Err(Failure::Child);
    }
    Ok(())
}

pub(super) fn verify_data(inbound: &Data, expected: &[u8; SECTOR_BYTES]) -> Result<(), Failure> {
    let mut data = [0; SECTOR_BYTES];
    inbound.read(DATA, &mut data);
    (data == *expected).then_some(()).ok_or(Failure::Child)
}
