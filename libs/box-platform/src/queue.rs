use virtio::split::{DESCRIPTOR_BYTES, RING_ELEMENTS, RING_INDEX, USED_ELEMENT_BYTES};

use crate::buffers::{Buffers, MAX_SEGMENTS, Segment};
use crate::{Fault, GuestMemory};

pub(crate) const QUEUE_SIZE: u16 = 256;

const HEAD_WORDS: usize = (QUEUE_SIZE as usize).div_ceil(u64::BITS as usize);

mod flag {
    pub(super) const NEXT: u16 = 1;
    pub(super) const WRITE: u16 = 1 << 1;
    pub(super) const INDIRECT: u16 = 1 << 2;
    pub(super) const NO_INTERRUPT: u16 = 1;
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Broken;

impl From<Fault> for Broken {
    fn from(_: Fault) -> Self {
        Self
    }
}

struct Descriptor {
    segment: Segment,
    flags: u16,
    next: u16,
}

impl Descriptor {
    fn decode(raw: [u8; DESCRIPTOR_BYTES]) -> Self {
        let raw = u128::from_le_bytes(raw);
        Self {
            segment: Segment {
                address: raw as u64,
                bytes: (raw >> 64) as u32,
            },
            flags: (raw >> 96) as u16,
            next: (raw >> 112) as u16,
        }
    }
}

#[derive(Debug)]
pub(crate) struct Chain {
    pub(crate) head: u16,
    pub(crate) readable: Buffers,
    pub(crate) writable: Buffers,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Queue {
    pub(crate) size: u16,
    pub(crate) enabled: bool,
    pub(crate) descriptors: u64,
    pub(crate) available: u64,
    pub(crate) used: u64,
    next_available: u16,
    next_used: u16,
    in_flight: [u64; HEAD_WORDS],
}

impl Queue {
    pub(crate) const RESET: Self = Self {
        size: QUEUE_SIZE,
        enabled: false,
        descriptors: 0,
        available: 0,
        used: 0,
        next_available: 0,
        next_used: 0,
        in_flight: [0; HEAD_WORDS],
    };

    // Every later ring address is in bounds because each ring's end is checked here.
    pub(crate) fn enable(&mut self) -> Result<(), Broken> {
        let size = u64::from(self.size);
        for (start, alignment, bytes) in [
            (
                self.descriptors,
                DESCRIPTOR_BYTES as u64,
                size * DESCRIPTOR_BYTES as u64,
            ),
            (self.available, 2, RING_ELEMENTS as u64 + size * 2),
            (
                self.used,
                4,
                RING_ELEMENTS as u64 + size * USED_ELEMENT_BYTES as u64,
            ),
        ] {
            if !start.is_multiple_of(alignment) || start.checked_add(bytes).is_none() {
                return Err(Broken);
            }
        }
        self.enabled = true;
        Ok(())
    }

    pub(crate) fn take(&mut self, memory: &impl GuestMemory) -> Result<Option<Chain>, Broken> {
        let published = read_u16(memory, self.available + RING_INDEX as u64)?;
        let waiting = published.wrapping_sub(self.next_available);
        if waiting == 0 {
            return Ok(None);
        }
        if waiting > self.size {
            return Err(Broken);
        }
        let slot = u64::from(self.next_available % self.size);
        let head = read_u16(memory, self.available + RING_ELEMENTS as u64 + slot * 2)?;
        if head >= self.size {
            return Err(Broken);
        }
        let word = self
            .in_flight
            .get_mut(usize::from(head / u64::BITS as u16))
            .ok_or(Broken)?;
        let bit = 1 << (u32::from(head) % u64::BITS);
        if *word & bit != 0 {
            return Err(Broken);
        }
        *word |= bit;
        self.next_available = self.next_available.wrapping_add(1);
        self.walk(memory, head).map(Some)
    }

    fn walk(&self, memory: &impl GuestMemory, head: u16) -> Result<Chain, Broken> {
        let mut chain = Chain {
            head,
            readable: Buffers::EMPTY,
            writable: Buffers::EMPTY,
        };
        let mut table = [[0; DESCRIPTOR_BYTES]; MAX_SEGMENTS];
        let mut indirect: Option<usize> = None;
        let mut index = head;
        // One visit more than the segment limit admits the descriptor that names a full table.
        for _ in 0..=MAX_SEGMENTS {
            let raw = if let Some(entries) = indirect {
                *table
                    .get(..entries)
                    .and_then(|table| table.get(usize::from(index)))
                    .ok_or(Broken)?
            } else {
                if index >= self.size {
                    return Err(Broken);
                }
                let mut raw = [0; DESCRIPTOR_BYTES];
                memory.read(
                    self.descriptors + u64::from(index) * DESCRIPTOR_BYTES as u64,
                    &mut raw,
                )?;
                raw
            };
            let Descriptor {
                segment,
                flags,
                next,
            } = Descriptor::decode(raw);
            if flags & flag::INDIRECT != 0 {
                let bytes = segment.bytes as usize;
                if indirect.is_some()
                    || flags & flag::NEXT != 0
                    || bytes == 0
                    || !bytes.is_multiple_of(DESCRIPTOR_BYTES)
                {
                    return Err(Broken);
                }
                let into = table.as_flattened_mut().get_mut(..bytes).ok_or(Broken)?;
                memory.read(segment.address, into)?;
                indirect = Some(bytes / DESCRIPTOR_BYTES);
                index = 0;
                continue;
            }
            if segment.bytes == 0 {
                return Err(Broken);
            }
            if flags & flag::WRITE != 0 {
                chain.writable.push(segment)?;
            } else if chain.writable.bytes() == 0 {
                chain.readable.push(segment)?;
            } else {
                return Err(Broken);
            }
            if flags & flag::NEXT == 0 {
                return Ok(chain);
            }
            index = next;
        }
        Err(Broken)
    }

    // Returns whether the driver wants an interrupt.
    pub(crate) fn finish(
        &mut self,
        memory: &mut impl GuestMemory,
        head: u16,
        written: u32,
    ) -> Result<bool, Broken> {
        let word = self
            .in_flight
            .get_mut(usize::from(head / u64::BITS as u16))
            .ok_or(Broken)?;
        let bit = 1 << (u32::from(head) % u64::BITS);
        if *word & bit == 0 {
            return Ok(false);
        }
        *word &= !bit;
        let slot = u64::from(self.next_used % self.size);
        let mut element = [0; USED_ELEMENT_BYTES];
        element[..4].copy_from_slice(&u32::from(head).to_le_bytes());
        element[4..].copy_from_slice(&written.to_le_bytes());
        memory.write(
            self.used + RING_ELEMENTS as u64 + slot * USED_ELEMENT_BYTES as u64,
            &element,
        )?;
        self.next_used = self.next_used.wrapping_add(1);
        memory.write(self.used + RING_INDEX as u64, &self.next_used.to_le_bytes())?;
        Ok(read_u16(memory, self.available)? & flag::NO_INTERRUPT == 0)
    }
}

fn read_u16(memory: &impl GuestMemory, address: u64) -> Result<u16, Fault> {
    let mut raw = [0; 2];
    memory.read(address, &mut raw)?;
    Ok(u16::from_le_bytes(raw))
}
