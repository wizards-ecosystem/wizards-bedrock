use native_abi::Call;
use native_abi::ring::{Opcode, flags};
use virtio::net::{Direction, Error, MAX_FRAME, PAGES, PAIRS, Received, Stream};

use super::{Awaited, Nic, QUEUE};
use crate::boot_program::Failure;
use crate::gate::call;
use crate::queue_pages::QueuePages;

pub(crate) struct Virtio {
    queue: u64,
    incoming: Stream,
    outgoing: Stream,
}

impl Virtio {
    fn notify(&self, direction: Direction) -> Result<(), Failure> {
        call(
            Call::NetworkNotify,
            Opcode::VirtioNetworkQueue,
            [self.queue, direction as u64, 0, 0, 0],
        )
        .map(|_| ())
    }

    fn refill(&mut self) -> Result<(), Failure> {
        self.incoming
            .refill(&mut QueuePages(QUEUE))
            .map_err(broken)?;
        self.notify(Direction::Receive)
    }
}

impl Nic for Virtio {
    const MEMORY: u64 = flags::NETWORK_QUEUE;
    const PAGES: usize = PAGES;
    const PAIRS: usize = PAIRS;
    const ATTACH: Opcode = Opcode::VirtioNetworkAttach;
    const ADDRESSES: Opcode = Opcode::VirtioNetworkQueue;
    const SHARD: u64 = flags::NETWORK_SHARD;

    fn open(queue: u64, pair: impl Fn(usize) -> [u64; 2]) -> Result<Self, Failure> {
        let addresses = core::array::from_fn(pair);
        let mut nic = Self {
            queue,
            incoming: Stream::new(Direction::Receive, addresses),
            outgoing: Stream::new(Direction::Transmit, addresses),
        };
        nic.refill()?;
        Ok(nic)
    }

    fn receive(
        &mut self,
        mut deliver: impl FnMut(&[u8]) -> Result<(), Failure>,
    ) -> Result<bool, Failure> {
        let mut frame = [0; MAX_FRAME];
        let mut used = false;
        loop {
            match self
                .incoming
                .receive(&QueuePages(QUEUE), &mut frame)
                .map_err(broken)?
            {
                Received::Pending => break,
                Received::Dropped => {}
                Received::Frame(length) => deliver(&frame[..length])?,
            }
            used = true;
        }
        if used {
            self.refill()?;
        }
        Ok(used)
    }

    fn room(&mut self) -> Result<usize, Failure> {
        self.outgoing.room(&QueuePages(QUEUE)).map_err(broken)
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), Failure> {
        self.outgoing
            .transmit(&mut QueuePages(QUEUE), frame)
            .map_err(broken)
    }

    fn flush(&mut self) -> Result<(), Failure> {
        self.outgoing
            .publish(&mut QueuePages(QUEUE))
            .map_err(broken)?;
        self.notify(Direction::Transmit)
    }

    fn arm(&mut self, awaited: Awaited) -> Result<bool, Failure> {
        let mut pages = QueuePages(QUEUE);
        let arrived = self.incoming.arm(&mut pages).map_err(broken)?;
        let sent =
            awaited == Awaited::ArrivalOrRoom && self.outgoing.arm(&mut pages).map_err(broken)?;
        Ok(arrived || sent)
    }
}

fn broken(_: Error) -> Failure {
    Failure::Child
}
