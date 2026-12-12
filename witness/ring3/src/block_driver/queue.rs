use native_abi::ring::{Opcode, Submission};
use native_abi::{Call, PAGE_BYTES};
use virtio::block;
use virtio::block::queue::{self, Batch, PAIRS, REQUESTS, Slot, verify_batch, verify_data};
use virtio::split::{self, Memory};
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
        let addresses = Self::addresses(session, generation, shard)?;
        Ok(Self::new(addresses, generation, shard))
    }

    pub(super) fn bind_many<const N: usize>(
        session: &mut Session,
        generation: u64,
        queues: &mut [Option<Self>],
    ) -> Result<(), Failure> {
        if N != queues.len() * PAIRS {
            return Err(Failure::Child);
        }
        let requests = core::array::from_fn(|index| Submission {
            length: (index / PAIRS) as u32,
            offset: (index % PAIRS) as u64,
            ..Submission::simple(Opcode::VirtioBlockQueue, 0, generation)
        });
        let answers = session.submit_batch::<N>(requests)?;
        for (shard, slot) in queues.iter_mut().enumerate() {
            let addresses = core::array::from_fn(|pair| {
                let answer = answers[shard * PAIRS + pair];
                [answer.value, answer.extra]
            });
            *slot = Some(Self::new(addresses, generation, shard));
        }
        Ok(())
    }

    pub(super) fn addresses(
        session: &mut Session,
        generation: u64,
        shard: usize,
    ) -> Result<[[u64; 2]; PAIRS], Failure> {
        let requests = core::array::from_fn(|pair| Submission {
            length: shard as u32,
            offset: pair as u64,
            ..Submission::simple(Opcode::VirtioBlockQueue, 0, generation)
        });
        Ok(session
            .submit_batch(requests)?
            .map(|answer| [answer.value, answer.extra]))
    }

    pub(super) fn new(addresses: [[u64; 2]; PAIRS], generation: u64, shard: usize) -> Self {
        Self {
            queue: queue::Queue::new(addresses),
            generation,
            shard: shard as u32,
        }
    }

    pub(super) fn submit(
        &mut self,
        operations: &[Operation<'_>],
        interrupt: bool,
    ) -> Result<Posted, Failure> {
        let batch = self
            .queue
            .submit(&mut Pages(self.shard as usize), operations, interrupt)
            .ok_or(Failure::Child)?;
        let sequence = notify(self.generation, self.shard)?;
        Ok(Posted { sequence, batch })
    }

    pub(super) fn complete(&mut self, posted: Posted) -> Result<(), Failure> {
        let memory = Pages(self.shard as usize);
        let mut ready = || self.queue.poll(&memory, posted.batch).ok_or(Failure::Child);
        if ready()? {
            return Ok(());
        }
        let deadline = uptime()?.saturating_add(INTERRUPT_TIMEOUT_NS);
        let mut sequence = posted.sequence;
        loop {
            sequence = call(
                Call::BlockWait,
                Opcode::VirtioBlockInterrupt,
                [
                    self.generation,
                    u64::from(self.shard),
                    sequence,
                    deadline,
                    0,
                ],
            )?;
            if ready()? {
                return Ok(());
            }
        }
    }

    pub(super) fn read_sector(&mut self, lba: u64) -> Result<[u8; SECTOR_BYTES], Failure> {
        let posted = self.submit(&[Operation::Read(lba)], true)?;
        self.complete(posted)?;
        self.read_member(posted, 0)
    }

    pub(super) fn read_member(
        &self,
        posted: Posted,
        member: usize,
    ) -> Result<[u8; SECTOR_BYTES], Failure> {
        let (pair, offset) = posted
            .batch
            .read_slot(member)
            .ok_or(Failure::Child)?
            .payload();
        let mut bytes = [0; SECTOR_BYTES];
        Pages(self.shard as usize).read(pair * 2 + 1, offset, &mut bytes);
        Ok(bytes)
    }

    pub(super) fn read_data(
        &self,
        posted: Posted,
        member: usize,
        expected: &[u8; SECTOR_BYTES],
    ) -> Result<(), Failure> {
        let slot = posted.batch.read_slot(member).ok_or(Failure::Child)?;
        verify_data(&Pages(self.shard as usize), slot, expected)
            .then_some(())
            .ok_or(Failure::Child)
    }
}

pub(super) fn notify(generation: u64, shard: u32) -> Result<u64, Failure> {
    call(
        Call::BlockNotify,
        Opcode::VirtioBlockNotify,
        [generation, u64::from(shard), 0, 0, 0],
    )
}

pub(super) fn uptime() -> Result<u64, Failure> {
    call(Call::Uptime, Opcode::Uptime, [0; 5])
}

fn call(call: Call, opcode: Opcode, arguments: [u64; 5]) -> Result<u64, Failure> {
    let answer = witness_rt::call_with(call, arguments) as i64;
    if answer >= 0 {
        Ok(answer as u64)
    } else {
        let status = u32::try_from(answer.unsigned_abs()).map_err(|_| Failure::Child)?;
        Err(Failure::Refused(opcode, status))
    }
}

pub(super) fn verify_read_batch(shard: usize) -> Result<(), Failure> {
    let memory = Pages(shard);
    if memory.read_index(1) != Some(REQUESTS as u16) {
        return Err(Failure::Child);
    }
    if !verify_batch(0, REQUESTS as u16, u32::MAX, |offset, bytes| {
        memory.read(1, offset, bytes)
    }) {
        return Err(Failure::Child);
    }
    for index in 0..REQUESTS as u16 {
        if !verify_data(&memory, Slot::at(index), &[0; SECTOR_BYTES]) {
            return Err(Failure::Child);
        }
    }
    Ok(())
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
