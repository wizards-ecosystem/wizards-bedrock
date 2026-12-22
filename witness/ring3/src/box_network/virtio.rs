use native_abi::Call;
use native_abi::ring::{Opcode, flags};
use virtio::net::{Direction, Error, MAX_FRAME, PAGES, PAIRS, Queue};

use super::{Nic, QUEUE};
use crate::boot_program::Failure;
use crate::queue_pages::QueuePages;
use crate::{VIRTIO_NETWORK, call};

pub(super) struct Virtio {
    generation: u64,
    incoming: Queue,
    outgoing: Queue,
    sequence: u64,
}

impl Virtio {
    fn notify(&self, direction: Direction) -> Result<u64, Failure> {
        call(
            Call::NetworkNotify,
            Opcode::VirtioNetworkQueue,
            [self.generation, direction as u64, 0, 0, 0],
        )
    }

    fn post(&mut self) -> Result<(), Failure> {
        self.incoming
            .receive(&mut QueuePages(QUEUE), 1)
            .map_err(broken)?;
        self.sequence = self.notify(Direction::Receive)?;
        Ok(())
    }
}

impl Nic for Virtio {
    const ROLE: u64 = VIRTIO_NETWORK;
    const MEMORY: u64 = flags::NETWORK_QUEUE;
    const PAGES: usize = PAGES;
    const PAIRS: usize = PAIRS;
    const ATTACH: Opcode = Opcode::VirtioNetworkAttach;
    const ADDRESSES: Opcode = Opcode::VirtioNetworkQueue;
    const SHARD: u64 = flags::NETWORK_SHARD;

    fn open(generation: u64, pair: impl Fn(usize) -> [u64; 2]) -> Result<Self, Failure> {
        let addresses = core::array::from_fn(pair);
        let mut nic = Self {
            generation,
            incoming: Queue::new(Direction::Receive, addresses),
            outgoing: Queue::new(Direction::Transmit, addresses),
            sequence: 0,
        };
        nic.post()?;
        Ok(nic)
    }

    fn receive(
        &mut self,
        mut deliver: impl FnMut(&[u8]) -> Result<(), Failure>,
    ) -> Result<bool, Failure> {
        let pages = QueuePages(QUEUE);
        let Some(received) = self.incoming.poll(&pages).map_err(broken)? else {
            return Ok(false);
        };
        let mut frame = [0; MAX_FRAME];
        for &packet in received.packets() {
            deliver(
                self.incoming
                    .read_frame(&pages, packet, &mut frame)
                    .map_err(broken)?,
            )?;
        }
        self.post()?;
        Ok(true)
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), Failure> {
        self.outgoing
            .transmit(&mut QueuePages(QUEUE), &[frame])
            .map_err(broken)?;
        self.notify(Direction::Transmit).map(|_| ())
    }

    fn transmitted(&mut self) -> Result<bool, Failure> {
        let done = self.outgoing.poll(&QueuePages(QUEUE)).map_err(broken)?;
        Ok(done.is_some())
    }

    fn wait(&mut self, deadline: u64) -> Result<(), Failure> {
        let queue = Direction::Receive as u64;
        self.sequence = call(
            Call::NetworkWait,
            Opcode::VirtioNetworkQueue,
            [self.generation, queue, self.sequence, deadline, 0],
        )?;
        Ok(())
    }
}

fn broken(_: Error) -> Failure {
    Failure::Child
}
