//! Intel 82574L legacy Ethernet descriptors.
#![no_std]
#![forbid(unsafe_code)]

use core::sync::atomic::{Ordering, fence};

pub mod register;

pub const PCI_ID: (u16, u16) = (0x8086, 0x10d3);
pub const DESCRIPTORS: usize = 64;
pub const DESCRIPTOR_BYTES: usize = 16;
pub const BUFFER_PAGES: usize = DESCRIPTORS / 2;
pub const PAGES: usize = 2 + 2 * BUFFER_PAGES;
pub const TX_RING_PAGE: usize = 0;
pub const RX_RING_PAGE: usize = 1;
pub const TX_BUFFERS: usize = 2;
pub const RX_BUFFERS: usize = TX_BUFFERS + BUFFER_PAGES;
pub const BUFFER_BYTES: usize = 2048;
pub const MAX_FRAME_BYTES: usize = 1514;
pub const MIN_FRAME_BYTES: usize = 60;

const DONE: u8 = 1;
const RX_END: u8 = 1 << 1;
const TX_ERRORS: u8 = 0x0e;
const TX_COMMAND: u8 = (1 << 3) | (1 << 1) | 1;

pub trait Memory {
    fn read(&self, page: usize, offset: usize, bytes: &mut [u8]) -> bool;
    fn write(&mut self, page: usize, offset: usize, bytes: &[u8]) -> bool;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Capacity,
    Memory,
    Frame,
    Transmit,
    Address,
}

#[derive(Debug)]
pub struct Transmit {
    ring: Ring,
}

#[derive(Debug)]
pub struct Receive {
    ring: Ring,
    fragmented: bool,
}

#[derive(Debug)]
struct Ring {
    buffers: [u64; BUFFER_PAGES],
    head: usize,
    tail: usize,
}

impl Ring {
    fn new(buffers: [u64; BUFFER_PAGES]) -> Result<Self, Error> {
        if buffers
            .iter()
            .any(|address| *address == 0 || address % (2 * BUFFER_BYTES) as u64 != 0)
        {
            return Err(Error::Address);
        }
        Ok(Self {
            buffers,
            head: 0,
            tail: 0,
        })
    }

    const fn capacity(&self) -> usize {
        (DESCRIPTORS - 1 + self.head - self.tail) % DESCRIPTORS
    }

    const fn advance(index: usize, count: usize) -> usize {
        (index + count) % DESCRIPTORS
    }

    fn descriptor(&self, index: usize) -> [u8; DESCRIPTOR_BYTES] {
        let mut descriptor = [0; DESCRIPTOR_BYTES];
        let address = self.buffers[index / 2] + Self::buffer_offset(index) as u64;
        descriptor[..8].copy_from_slice(&address.to_le_bytes());
        descriptor
    }

    const fn buffer_offset(index: usize) -> usize {
        (index % 2) * BUFFER_BYTES
    }

    fn completion(
        &mut self,
        memory: &impl Memory,
        page: usize,
    ) -> Result<Option<(usize, u8)>, Error> {
        if self.head == self.tail {
            return Ok(None);
        }
        let index = self.head;
        let mut status = [0];
        if !memory.read(page, index * DESCRIPTOR_BYTES + 12, &mut status) {
            return Err(Error::Memory);
        }
        if status[0] & DONE == 0 {
            return Ok(None);
        }
        fence(Ordering::Acquire);
        self.head = Self::advance(self.head, 1);
        Ok(Some((index, status[0])))
    }

    fn publish(&mut self, count: usize) -> u32 {
        fence(Ordering::Release);
        self.tail = Self::advance(self.tail, count);
        self.tail as u32
    }
}

impl Transmit {
    pub fn new(buffers: [u64; BUFFER_PAGES]) -> Result<Self, Error> {
        Ok(Self {
            ring: Ring::new(buffers)?,
        })
    }

    pub fn post(&mut self, memory: &mut impl Memory, frames: &[&[u8]]) -> Result<u32, Error> {
        if frames.is_empty() || frames.len() > self.ring.capacity() {
            return Err(Error::Capacity);
        }
        for (member, frame) in frames.iter().enumerate() {
            if !(MIN_FRAME_BYTES..=MAX_FRAME_BYTES).contains(&frame.len()) {
                return Err(Error::Frame);
            }
            let index = Ring::advance(self.ring.tail, member);
            let mut descriptor = self.ring.descriptor(index);
            descriptor[8..10].copy_from_slice(&(frame.len() as u16).to_le_bytes());
            descriptor[11] = TX_COMMAND;
            if !memory.write(TX_BUFFERS + index / 2, Ring::buffer_offset(index), frame)
                || !memory.write(TX_RING_PAGE, index * DESCRIPTOR_BYTES, &descriptor)
            {
                return Err(Error::Memory);
            }
        }
        Ok(self.ring.publish(frames.len()))
    }

    pub fn complete(&mut self, memory: &impl Memory) -> Result<bool, Error> {
        let Some((_, status)) = self.ring.completion(memory, TX_RING_PAGE)? else {
            return Ok(false);
        };
        if status & TX_ERRORS != 0 {
            return Err(Error::Transmit);
        }
        Ok(true)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Received {
    Pending,
    Dropped,
    Frame(usize),
}

impl Receive {
    pub fn new(buffers: [u64; BUFFER_PAGES]) -> Result<Self, Error> {
        Ok(Self {
            ring: Ring::new(buffers)?,
            fragmented: false,
        })
    }

    pub fn post(&mut self, memory: &mut impl Memory, count: usize) -> Result<u32, Error> {
        if count == 0 || count > self.ring.capacity() {
            return Err(Error::Capacity);
        }
        for member in 0..count {
            let index = Ring::advance(self.ring.tail, member);
            let descriptor = self.ring.descriptor(index);
            if !memory.write(RX_RING_PAGE, index * DESCRIPTOR_BYTES, &descriptor) {
                return Err(Error::Memory);
            }
        }
        Ok(self.ring.publish(count))
    }

    pub fn complete(
        &mut self,
        memory: &impl Memory,
        frame: &mut [u8; MAX_FRAME_BYTES],
    ) -> Result<Received, Error> {
        let Some((index, status)) = self.ring.completion(memory, RX_RING_PAGE)? else {
            return Ok(Received::Pending);
        };
        let mut result = [0; 6];
        if !memory.read(RX_RING_PAGE, index * DESCRIPTOR_BYTES + 8, &mut result) {
            return Err(Error::Memory);
        }
        let length = usize::from(u16::from_le_bytes([result[0], result[1]]));
        let more = status & RX_END == 0;
        let fragmented = core::mem::replace(&mut self.fragmented, more);
        if fragmented
            || more
            || result[5] != 0
            || !(MIN_FRAME_BYTES..=frame.len()).contains(&length)
        {
            return Ok(Received::Dropped);
        }
        if !memory.read(
            RX_BUFFERS + index / 2,
            Ring::buffer_offset(index),
            &mut frame[..length],
        ) {
            return Err(Error::Memory);
        }
        Ok(Received::Frame(length))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Batch {
    receive: u32,
    transmit: u32,
}

impl Batch {
    pub fn new(receive: u32, transmit: u32) -> Option<Self> {
        (receive < DESCRIPTORS as u32 && transmit < DESCRIPTORS as u32)
            .then_some(Self { receive, transmit })
    }

    // A tail names the first descriptor beyond the batch, including at wraparound.
    pub fn completed(
        self,
        mut read: impl FnMut(usize, usize, &mut [u8]) -> bool,
    ) -> Result<bool, Error> {
        for (page, tail) in [(RX_RING_PAGE, self.receive), (TX_RING_PAGE, self.transmit)] {
            let latest = Ring::advance(tail as usize, DESCRIPTORS - 1);
            let mut status = [0];
            if !read(page, latest * DESCRIPTOR_BYTES + 12, &mut status) {
                return Err(Error::Memory);
            }
            if status[0] & DONE == 0 {
                return Ok(false);
            }
        }
        fence(Ordering::Acquire);
        Ok(true)
    }
}

pub trait CompletionSignal {
    type Error;

    fn publish(&mut self, receive: u32, transmit: u32) -> Result<u64, Self::Error>;
    fn wait(&mut self, sequence: u64) -> Result<u64, Self::Error>;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ExchangeError<E> {
    Ring(Error),
    Signal(E),
}

#[derive(Debug)]
pub struct Pair {
    transmit: Transmit,
    receive: Receive,
}

impl Pair {
    pub fn new(tx: [u64; BUFFER_PAGES], rx: [u64; BUFFER_PAGES]) -> Result<Self, Error> {
        Ok(Self {
            transmit: Transmit::new(tx)?,
            receive: Receive::new(rx)?,
        })
    }

    pub fn post_receive(&mut self, memory: &mut impl Memory, count: usize) -> Result<u32, Error> {
        self.receive.post(memory, count)
    }

    pub fn exchange<S: CompletionSignal>(
        &mut self,
        memory: &mut impl Memory,
        frames: &[&[u8]],
        signal: &mut S,
        verify: impl Fn(usize, &[u8]) -> bool,
    ) -> Result<(), ExchangeError<S::Error>> {
        let tail = self
            .transmit
            .post(memory, frames)
            .map_err(ExchangeError::Ring)?;
        let receive = self
            .receive
            .post(memory, frames.len())
            .map_err(ExchangeError::Ring)?;
        let mut sequence = signal
            .publish(receive, tail)
            .map_err(ExchangeError::Signal)?;
        for _ in frames {
            while !self
                .transmit
                .complete(memory)
                .map_err(ExchangeError::Ring)?
            {
                sequence = signal.wait(sequence).map_err(ExchangeError::Signal)?;
            }
        }
        let mut frame = [0; MAX_FRAME_BYTES];
        for index in 0..frames.len() {
            loop {
                match self
                    .receive
                    .complete(memory, &mut frame)
                    .map_err(ExchangeError::Ring)?
                {
                    Received::Pending => {
                        sequence = signal.wait(sequence).map_err(ExchangeError::Signal)?;
                    }
                    Received::Frame(length) if verify(index, &frame[..length]) => break,
                    _ => return Err(ExchangeError::Ring(Error::Frame)),
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Batch, DESCRIPTOR_BYTES, DESCRIPTORS, DONE, RX_RING_PAGE, TX_RING_PAGE};

    #[test]
    fn batched_wait_requires_both_completion_descriptors_after_wrap() {
        let Some(batch) = Batch::new(0, 1) else {
            panic!("valid wrapped tails were refused");
        };
        let done = |page, offset| {
            (page == RX_RING_PAGE && offset == (DESCRIPTORS - 1) * DESCRIPTOR_BYTES + 12)
                || (page == TX_RING_PAGE && offset == 12)
        };
        for transmit_done in [false, true] {
            let complete = batch.completed(|page, offset, status| {
                if done(page, offset) && (page == RX_RING_PAGE || transmit_done) {
                    status[0] = DONE;
                }
                true
            });
            assert_eq!(
                complete,
                Ok(transmit_done),
                "both posted tails must complete"
            );
        }
    }
}
