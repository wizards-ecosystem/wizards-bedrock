use e1000e::{
    BUFFER_PAGES, DESCRIPTORS, Error, MAX_FRAME_BYTES, MIN_FRAME_BYTES, PAGES, Receive, Received,
    Transmit,
};
use native_abi::Call;
use native_abi::ring::{Opcode, flags};

use super::{Nic, QUEUE};
use crate::boot_program::Failure;
use crate::queue_pages::QueuePages;
use crate::{E1000E_NETWORK, call};

const NO_TAIL: u64 = u64::MAX;

pub(super) struct E1000e {
    generation: u64,
    incoming: Receive,
    outgoing: Transmit,
    sequence: u64,
}

impl E1000e {
    fn notify(&self, receive: u64, transmit: u64) -> Result<u64, Failure> {
        call(
            Call::E1000eNotify,
            Opcode::E1000eQueue,
            [self.generation, receive, transmit, 0, 0],
        )
    }

    fn post(&mut self, count: usize) -> Result<(), Failure> {
        let tail = self
            .incoming
            .post(&mut QueuePages(QUEUE), count)
            .map_err(broken)?;
        self.sequence = self.notify(tail.into(), NO_TAIL)?;
        Ok(())
    }
}

impl Nic for E1000e {
    const ROLE: u64 = E1000E_NETWORK;
    const MEMORY: u64 = flags::E1000E_QUEUE;
    const PAGES: usize = PAGES;
    const PAIRS: usize = BUFFER_PAGES;
    const ATTACH: Opcode = Opcode::E1000eAttach;
    const ADDRESSES: Opcode = Opcode::E1000eQueue;
    const SHARD: u64 = flags::E1000E_SHARD;

    fn open(generation: u64, pair: impl Fn(usize) -> [u64; 2]) -> Result<Self, Failure> {
        let buffers = |side: usize| core::array::from_fn(|index| pair(index)[side]);
        let mut nic = Self {
            generation,
            incoming: Receive::new(buffers(1)).map_err(broken)?,
            outgoing: Transmit::new(buffers(0)).map_err(broken)?,
            sequence: 0,
        };
        nic.post(DESCRIPTORS - 1)?;
        Ok(nic)
    }

    fn receive(
        &mut self,
        mut deliver: impl FnMut(&[u8]) -> Result<(), Failure>,
    ) -> Result<bool, Failure> {
        let mut frame = [0; MAX_FRAME_BYTES];
        let mut used = 0;
        loop {
            match self
                .incoming
                .complete(&QueuePages(QUEUE), &mut frame)
                .map_err(broken)?
            {
                Received::Pending => break,
                Received::Dropped => {}
                Received::Frame(length) => deliver(&frame[..length])?,
            }
            used += 1;
        }
        if used != 0 {
            self.post(used)?;
        }
        Ok(used != 0)
    }

    fn transmit(&mut self, frame: &[u8]) -> Result<(), Failure> {
        let mut padded = [0; MIN_FRAME_BYTES];
        let frame = match padded.get_mut(..frame.len()) {
            Some(start) => {
                start.copy_from_slice(frame);
                &padded
            }
            None => frame,
        };
        let tail = self
            .outgoing
            .post(&mut QueuePages(QUEUE), &[frame])
            .map_err(broken)?;
        self.notify(NO_TAIL, tail.into()).map(|_| ())
    }

    fn transmitted(&mut self) -> Result<bool, Failure> {
        self.outgoing.complete(&QueuePages(QUEUE)).map_err(broken)
    }

    fn wait(&mut self, deadline: u64) -> Result<(), Failure> {
        self.sequence = call(
            Call::E1000eWait,
            Opcode::E1000eQueue,
            [self.generation, self.sequence, deadline, 0, 0],
        )?;
        Ok(())
    }
}

fn broken(_: Error) -> Failure {
    Failure::Child
}
