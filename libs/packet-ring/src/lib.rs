#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

use core::fmt;
use core::sync::atomic::{Ordering, fence};

#[cfg(test)]
mod tests;

// Each side writes one line of its own, and only the producer writes slots.
const PRODUCED: usize = 0;
const PRODUCER_SLEEPS: usize = 4;
const LOST: usize = 8;
const CONSUMED: usize = 64;
const CONSUMER_SLEEPS: usize = 68;
const SLOTS_AT: usize = 128;
const HEADER_BYTES: usize = 4;
const LINE_BYTES: usize = 64;

// One ring's bytes, from its first. The peer may change any of them at any time.
pub trait Memory {
    // One aligned 32-bit access each.
    fn load(&self, at: usize) -> u32;
    fn store(&mut self, at: usize, value: u32);
    fn read(&self, at: usize, into: &mut [u8]);
    fn write(&mut self, at: usize, bytes: &[u8]);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Layout {
    slots: u32,
    slot_bytes: usize,
}

impl Layout {
    pub const fn new(slots: u32, slot_bytes: usize) -> Self {
        assert!(
            slots.is_power_of_two() && slots <= 1 << 16,
            "a ring's slot count is not a power of two up to 65536"
        );
        assert!(
            slot_bytes.is_multiple_of(LINE_BYTES)
                && slot_bytes > 0
                && slot_bytes - HEADER_BYTES <= u16::MAX as usize,
            "a ring's slot is not whole cache lines that a 16-bit length covers"
        );
        Self { slots, slot_bytes }
    }

    pub const fn bytes(self) -> usize {
        SLOTS_AT + self.slots as usize * self.slot_bytes
    }

    pub const fn message_bytes(self) -> usize {
        self.slot_bytes - HEADER_BYTES
    }

    const fn slot(self, position: u32) -> usize {
        SLOTS_AT + (position & (self.slots - 1)) as usize * self.slot_bytes
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Index,
    Length,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Index => "ring index outside the ring",
            Self::Length => "message longer than its slot",
        })
    }
}

impl core::error::Error for Error {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Message {
    pub kind: u16,
    pub length: usize,
}

// Each side stores one word and then loads the other's. Without this fence a load can pass the
// store before it, and a message published as the peer falls asleep then wakes nobody.
fn order_store_before_load() {
    fence(Ordering::SeqCst);
}

#[derive(Debug)]
pub struct Producer<M> {
    memory: M,
    layout: Layout,
    next: u32,
    published: u32,
    consumed: u32,
    lost: u32,
}

impl<M: Memory> Producer<M> {
    // Over a ring that is all zero and has had no other producer.
    pub const fn new(memory: M, layout: Layout) -> Self {
        Self {
            memory,
            layout,
            next: 0,
            published: 0,
            consumed: 0,
            lost: 0,
        }
    }

    fn refresh(&mut self) -> Result<(), Error> {
        let consumed = self.memory.load(CONSUMED);
        let held = self.next.wrapping_sub(consumed);
        if !(self.next.wrapping_sub(self.published)..=self.layout.slots).contains(&held) {
            return Err(Error::Index);
        }
        fence(Ordering::Acquire);
        self.consumed = consumed;
        Ok(())
    }

    const fn free(&self) -> u32 {
        self.layout.slots - self.next.wrapping_sub(self.consumed)
    }

    pub fn has_room(&mut self) -> Result<bool, Error> {
        if self.free() == 0 {
            self.refresh()?;
        }
        Ok(self.free() != 0)
    }

    // Answers false when the ring is full.
    pub fn push(&mut self, kind: u16, bytes: &[u8]) -> Result<bool, Error> {
        let length = u16::try_from(bytes.len())
            .ok()
            .filter(|_| bytes.len() <= self.layout.message_bytes())
            .ok_or(Error::Length)?;
        if !self.has_room()? {
            return Ok(false);
        }
        let slot = self.layout.slot(self.next);
        self.memory
            .store(slot, u32::from(length) | u32::from(kind) << 16);
        self.memory.write(slot + HEADER_BYTES, bytes);
        self.next = self.next.wrapping_add(1);
        Ok(true)
    }

    // Counts, where the consumer can read it, a message that found no room and will not be sent.
    pub fn count_loss(&mut self) {
        self.lost = self.lost.wrapping_add(1);
        self.memory.store(LOST, self.lost);
    }

    // Shows the consumer what was pushed; answers whether to raise its event.
    pub fn publish(&mut self) -> bool {
        if self.published == self.next {
            return false;
        }
        fence(Ordering::Release);
        self.memory.store(PRODUCED, self.next);
        self.published = self.next;
        order_store_before_load();
        self.memory.load(CONSUMER_SLEEPS) != 0
    }

    // Asks for a raise when a slot is released; answers whether the ring is still full.
    pub fn prepare_sleep(&mut self) -> Result<bool, Error> {
        self.memory.store(PRODUCER_SLEEPS, 1);
        order_store_before_load();
        self.refresh()?;
        Ok(self.free() == 0)
    }

    pub fn end_sleep(&mut self) {
        self.memory.store(PRODUCER_SLEEPS, 0);
    }
}

#[derive(Debug)]
pub struct Consumer<M> {
    memory: M,
    layout: Layout,
    next: u32,
    released: u32,
    produced: u32,
}

impl<M: Memory> Consumer<M> {
    // Over a ring that is all zero and has had no other consumer.
    pub const fn new(memory: M, layout: Layout) -> Self {
        Self {
            memory,
            layout,
            next: 0,
            released: 0,
            produced: 0,
        }
    }

    fn refresh(&mut self) -> Result<(), Error> {
        let produced = self.memory.load(PRODUCED);
        let held = produced.wrapping_sub(self.released);
        if !(self.next.wrapping_sub(self.released)..=self.layout.slots).contains(&held) {
            return Err(Error::Index);
        }
        fence(Ordering::Acquire);
        self.produced = produced;
        Ok(())
    }

    // Copies the next message out. Its slot stays taken until `release`.
    pub fn pop(&mut self, into: &mut [u8]) -> Result<Option<Message>, Error> {
        if self.next == self.produced {
            self.refresh()?;
            if self.next == self.produced {
                return Ok(None);
            }
        }
        let slot = self.layout.slot(self.next);
        let header = self.memory.load(slot);
        let length = usize::from(header as u16);
        if length > self.layout.message_bytes() {
            return Err(Error::Length);
        }
        let into = into.get_mut(..length).ok_or(Error::Length)?;
        self.memory.read(slot + HEADER_BYTES, into);
        self.next = self.next.wrapping_add(1);
        Ok(Some(Message {
            kind: (header >> 16) as u16,
            length,
        }))
    }

    // Returns the slots of what was popped; answers whether to raise the producer's event.
    pub fn release(&mut self) -> bool {
        if self.released == self.next {
            return false;
        }
        fence(Ordering::Release);
        self.memory.store(CONSUMED, self.next);
        self.released = self.next;
        order_store_before_load();
        self.memory.load(PRODUCER_SLEEPS) != 0
    }

    // Asks for a raise when a message is published; answers whether the ring is still empty.
    pub fn prepare_sleep(&mut self) -> Result<bool, Error> {
        self.memory.store(CONSUMER_SLEEPS, 1);
        order_store_before_load();
        self.refresh()?;
        Ok(self.next == self.produced)
    }

    pub fn end_sleep(&mut self) {
        self.memory.store(CONSUMER_SLEEPS, 0);
    }
}
