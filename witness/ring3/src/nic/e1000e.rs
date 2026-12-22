use e1000e::{
    BUFFER_PAGES, DESCRIPTORS, Error, MAX_FRAME_BYTES, MIN_FRAME_BYTES, PAGES, Receive, Received,
    Transmit,
};
use native_abi::Call;
use native_abi::ring::{Opcode, flags};

use super::{Awaited, Nic, QUEUE};
use crate::boot_program::Failure;
use crate::gate::call;
use crate::queue_pages::QueuePages;

const NO_TAIL: u64 = u64::MAX;

pub(crate) struct E1000e {
    queue: u64,
    incoming: Receive,
    outgoing: Transmit,
    // Frames given to the card and not seen sent yet, and the tail that covers them.
    sending: usize,
    tail: u32,
}

impl E1000e {
    fn notify(&self, receive: u64, transmit: u64) -> Result<(), Failure> {
        call(
            Call::E1000eNotify,
            Opcode::E1000eQueue,
            [self.queue, receive, transmit, 0, 0],
        )
        .map(|_| ())
    }

    fn post(&mut self, count: usize) -> Result<(), Failure> {
        let tail = self
            .incoming
            .post(&mut QueuePages(QUEUE), count)
            .map_err(broken)?;
        self.notify(tail.into(), NO_TAIL)
    }
}

impl Nic for E1000e {
    const MEMORY: u64 = flags::E1000E_QUEUE;
    const PAGES: usize = PAGES;
    const PAIRS: usize = BUFFER_PAGES;
    const ATTACH: Opcode = Opcode::E1000eAttach;
    const ADDRESSES: Opcode = Opcode::E1000eQueue;
    const SHARD: u64 = flags::E1000E_SHARD;

    fn open(queue: u64, pair: impl Fn(usize) -> [u64; 2]) -> Result<Self, Failure> {
        let buffers = |side: usize| core::array::from_fn(|index| pair(index)[side]);
        let mut nic = Self {
            queue,
            incoming: Receive::new(buffers(1)).map_err(broken)?,
            outgoing: Transmit::new(buffers(0)).map_err(broken)?,
            sending: 0,
            tail: 0,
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

    fn room(&mut self) -> Result<usize, Failure> {
        while self.outgoing.complete(&QueuePages(QUEUE)).map_err(broken)? {
            self.sending -= 1;
        }
        Ok(DESCRIPTORS - 1 - self.sending)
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
        self.tail = self
            .outgoing
            .post(&mut QueuePages(QUEUE), &[frame])
            .map_err(broken)?;
        self.sending += 1;
        Ok(())
    }

    fn flush(&mut self) -> Result<(), Failure> {
        self.notify(NO_TAIL, self.tail.into())
    }

    // The card interrupts for every descriptor it writes back, after the write.
    fn arm(&mut self, _: Awaited) -> Result<bool, Failure> {
        Ok(false)
    }
}

fn broken(_: Error) -> Failure {
    Failure::Child
}
