use core::sync::atomic::{Ordering, fence};

use crate::split::{self, DESCRIPTOR_BYTES, Memory, USED_ELEMENT_BYTES};

pub const DEPTH: u16 = 32;
pub const CONTROL_QUEUE: u64 = 1 << 17;
pub const MULTIQUEUE: u64 = 1 << 22;
pub const MAX_QUEUE_PAIRS: u32 = 8;
pub const BATCH: usize = DEPTH as usize;
pub const AVAILABLE: usize = BATCH * DESCRIPTOR_BYTES;
const USED_EVENT: usize = AVAILABLE + split::RING_ELEMENTS + BATCH * size_of::<u16>();
const PAGE_BYTES: usize = 4096;
const SLOT_BYTES: usize = PAGE_BYTES / 2;
const HEADER_BYTES: usize = 12;
pub const MIN_FRAME: usize = 14;
pub const MAX_FRAME: usize = 1514;
const BUFFER_BYTES: usize = HEADER_BYTES + MAX_FRAME;

pub const PAIRS: usize = 2 + BATCH.div_ceil(PAGE_BYTES / SLOT_BYTES);
pub const PAGES: usize = PAIRS * 2;

#[derive(Clone, Copy, Eq, PartialEq, Debug)]
pub enum Direction {
    Receive = 0,
    Transmit = 1,
}

impl Direction {
    fn ring(self) -> usize {
        self as usize * 2
    }

    fn buffer(self, head: usize) -> (usize, usize) {
        let slots = PAGE_BYTES / SLOT_BYTES;
        let direction = usize::from(self == Self::Receive);
        (
            (2 + head / slots) * 2 + direction,
            head % slots * SLOT_BYTES,
        )
    }
}

#[derive(Debug)]
pub struct Queue {
    direction: Direction,
    addresses: [[u64; 2]; PAIRS],
    submitted: u16,
    completed: u16,
}

#[derive(Clone, Copy, Debug)]
pub enum Error {
    Queue,
    Memory,
    Completion,
}

pub trait CompletionSignal {
    type Error;

    fn notify(&mut self, direction: Direction) -> Result<u64, Self::Error>;
    fn wait(&mut self, direction: Direction, after: u64) -> Result<u64, Self::Error>;
}

#[derive(Debug)]
pub enum ExchangeError<E> {
    Ring(Error),
    Payload { member: usize },
    Signal(E),
}

#[derive(Debug)]
pub struct Pair {
    receive: Queue,
    transmit: Queue,
}

impl Pair {
    pub const fn new(addresses: [[u64; 2]; PAIRS]) -> Self {
        Self {
            receive: Queue::new(Direction::Receive, addresses),
            transmit: Queue::new(Direction::Transmit, addresses),
        }
    }

    pub fn post_receive<T: CompletionSignal>(
        &mut self,
        memory: &mut impl Memory,
        count: usize,
        signal: &mut T,
    ) -> Result<(), ExchangeError<T::Error>> {
        self.receive
            .receive(memory, count)
            .map_err(ExchangeError::Ring)?;
        signal
            .notify(Direction::Receive)
            .map(|_| ())
            .map_err(ExchangeError::Signal)
    }

    pub fn exchange<T: CompletionSignal>(
        &mut self,
        memory: &mut impl Memory,
        frames: &[&[u8]],
        signal: &mut T,
        mut check: impl FnMut(usize, &[u8]) -> bool,
    ) -> Result<(), ExchangeError<T::Error>> {
        self.post_receive(memory, frames.len(), signal)?;
        self.transmit
            .transmit(memory, frames)
            .map_err(ExchangeError::Ring)?;
        let before = signal
            .notify(Direction::Transmit)
            .map_err(ExchangeError::Signal)?;
        let mut sequence = signal
            .wait(Direction::Transmit, before)
            .map_err(ExchangeError::Signal)?;
        let mut transmitting = true;
        let mut receiving = true;
        let mut buffer = [0; MAX_FRAME];
        loop {
            if transmitting {
                transmitting = self
                    .transmit
                    .poll(memory)
                    .map_err(ExchangeError::Ring)?
                    .is_none();
            }
            if receiving
                && let Some(received) = self.receive.poll(memory).map_err(ExchangeError::Ring)?
            {
                for (member, &packet) in received.packets().iter().enumerate() {
                    let frame = self
                        .receive
                        .read_frame(memory, packet, &mut buffer)
                        .map_err(ExchangeError::Ring)?;
                    if !check(member, frame) {
                        return Err(ExchangeError::Payload { member });
                    }
                }
                receiving = false;
            }
            let pending = match (transmitting, receiving) {
                (true, _) => Direction::Transmit,
                (false, true) => Direction::Receive,
                (false, false) => return Ok(()),
            };
            sequence = signal
                .wait(pending, sequence)
                .map_err(ExchangeError::Signal)?;
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct Packet {
    head: u16,
    bytes: usize,
}

#[derive(Debug)]
pub struct Completed {
    entries: [Packet; BATCH],
    count: usize,
}

impl Completed {
    pub fn packets(&self) -> &[Packet] {
        &self.entries[..self.count]
    }
}

impl Queue {
    pub const fn new(direction: Direction, addresses: [[u64; 2]; PAIRS]) -> Self {
        Self {
            direction,
            addresses,
            submitted: 0,
            completed: 0,
        }
    }

    pub fn receive(&mut self, memory: &mut impl Memory, count: usize) -> Result<(), Error> {
        if self.direction != Direction::Receive {
            return Err(Error::Queue);
        }
        self.submit(memory, count, |_| None)
    }

    pub fn transmit(&mut self, memory: &mut impl Memory, frames: &[&[u8]]) -> Result<(), Error> {
        if self.direction != Direction::Transmit {
            return Err(Error::Queue);
        }
        self.submit(memory, frames.len(), |index| Some(frames[index]))
    }

    fn submit<'frame>(
        &mut self,
        memory: &mut impl Memory,
        count: usize,
        frame: impl Fn(usize) -> Option<&'frame [u8]>,
    ) -> Result<(), Error> {
        if self.submitted != self.completed || !(1..=BATCH).contains(&count) {
            return Err(Error::Queue);
        }
        let ring = self.direction.ring();
        for member in 0..count {
            let head = self.submitted.wrapping_add(member as u16) % DEPTH;
            let (page, offset) = self.direction.buffer(usize::from(head));
            let bytes = if let Some(frame) = frame(member) {
                if !(MIN_FRAME..=MAX_FRAME).contains(&frame.len()) {
                    return Err(Error::Queue);
                }
                if !memory.write(page, offset, &[0; HEADER_BYTES])
                    || !memory.write(page, offset + HEADER_BYTES, frame)
                {
                    return Err(Error::Memory);
                }
                HEADER_BYTES + frame.len()
            } else {
                BUFFER_BYTES
            };
            let address = self.addresses[page / 2][page % 2] + offset as u64;
            let descriptor = split::descriptor(
                address,
                bytes as u32,
                self.direction == Direction::Receive,
                None,
            );
            if !memory.write(ring, usize::from(head) * DESCRIPTOR_BYTES, &descriptor)
                || !memory.write_index(
                    ring,
                    AVAILABLE + split::RING_ELEMENTS + usize::from(head) * 2,
                    head,
                )
            {
                return Err(Error::Memory);
            }
        }
        let submitted = self.submitted.wrapping_add(count as u16);
        if !memory.write_index(ring, USED_EVENT, submitted.wrapping_sub(1)) {
            return Err(Error::Memory);
        }
        fence(Ordering::Release);
        if !memory.write_index(ring, AVAILABLE + split::RING_INDEX, submitted) {
            return Err(Error::Memory);
        }
        self.submitted = submitted;
        Ok(())
    }

    pub fn poll(&mut self, memory: &impl Memory) -> Result<Option<Completed>, Error> {
        let used = self.direction.ring() + 1;
        let pending = self.submitted.wrapping_sub(self.completed);
        let next = memory.read_index(used).ok_or(Error::Memory)?;
        match next.wrapping_sub(self.completed).cmp(&pending) {
            core::cmp::Ordering::Less => return Ok(None),
            core::cmp::Ordering::Greater => return Err(Error::Completion),
            core::cmp::Ordering::Equal => {}
        }
        fence(Ordering::Acquire);
        let count = usize::from(pending);
        let mut entries = [Packet { head: 0, bytes: 0 }; BATCH];
        let mut seen = 0u32;
        for (index, entry) in entries[..count].iter_mut().enumerate() {
            let slot = self.completed.wrapping_add(index as u16) % DEPTH;
            let mut used_entry = [0; USED_ELEMENT_BYTES];
            let offset = split::RING_ELEMENTS + usize::from(slot) * USED_ELEMENT_BYTES;
            if !memory.read(used, offset, &mut used_entry) {
                return Err(Error::Memory);
            }
            let [head, bytes] = used_entry.as_chunks::<4>().0 else {
                return Err(Error::Completion);
            };
            let head = u32::from_le_bytes(*head);
            if head >= u32::from(DEPTH) {
                return Err(Error::Completion);
            }
            let head = head as u16;
            let member = head
                .wrapping_add(DEPTH)
                .wrapping_sub(self.completed % DEPTH)
                % DEPTH;
            let bit = 1 << member;
            if member >= pending || seen & bit != 0 {
                return Err(Error::Completion);
            }
            seen |= bit;
            let bytes = u32::from_le_bytes(*bytes) as usize;
            let bytes = match self.direction {
                Direction::Transmit if bytes == 0 => 0,
                Direction::Receive
                    if (HEADER_BYTES + MIN_FRAME..=BUFFER_BYTES).contains(&bytes) =>
                {
                    bytes - HEADER_BYTES
                }
                _ => return Err(Error::Completion),
            };
            *entry = Packet { head, bytes };
        }
        self.completed = next;
        Ok(Some(Completed { entries, count }))
    }

    pub fn read_frame<'buffer>(
        &self,
        memory: &impl Memory,
        packet: Packet,
        buffer: &'buffer mut [u8],
    ) -> Result<&'buffer [u8], Error> {
        if self.direction != Direction::Receive || packet.bytes < MIN_FRAME {
            return Err(Error::Queue);
        }
        let frame = buffer.get_mut(..packet.bytes).ok_or(Error::Memory)?;
        let (page, offset) = self.direction.buffer(usize::from(packet.head));
        let mut offloads = [0; 2];
        if !memory.read(page, offset, &mut offloads) {
            return Err(Error::Memory);
        }
        if offloads != [0; 2] {
            return Err(Error::Completion);
        }
        memory
            .read(page, offset + HEADER_BYTES, frame)
            .then_some(frame as &[u8])
            .ok_or(Error::Memory)
    }
}
