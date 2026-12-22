use native_abi::ring::{Opcode, Submission};
use native_abi::{PAGE_BYTES, Rights};
use virtio::split::{self, Memory};
use witness_rt::Data;

use crate::boot_program::{BootProgram, Failure};
use crate::packet::send_packet;

// The loan a network pair belongs to: `card` is the flag that names the card.
#[derive(Clone, Copy)]
pub(super) struct Loan {
    pub(super) world: u64,
    pub(super) card: u64,
    pub(super) generation: u64,
}

pub(super) fn open_pair(program: &mut BootProgram, loan: Loan, shard: u32) -> Result<u64, Failure> {
    Ok(program
        .session
        .submit(Submission {
            length: shard,
            flags: loan.card,
            ..Submission::about(Opcode::NetworkQueueOpen, 0, loan.world, loan.generation)
        })?
        .value)
}

// Moves a pair's one handle to the driver at the other end of `channel`.
pub(super) fn send_pair(
    program: &mut BootProgram,
    channel: u64,
    queue: u64,
) -> Result<(), Failure> {
    let rights = Rights::READ.union(Rights::WRITE);
    send_packet(
        &mut program.session,
        &mut program.data,
        channel,
        &[],
        &[(queue, rights)],
    )
}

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
