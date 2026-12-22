use virtio_queue::{DESCRIPTOR_BYTES, RING_ELEMENTS, RING_INDEX, USED_ELEMENT_BYTES};
#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_verify};

use crate::GuestMemory;
use crate::buffers::{Buffers, MAX_SEGMENTS, Segment};

#[verus_verify]
pub const QUEUE_SIZE: u16 = 256;

#[verus_verify]
const TABLE_BYTES: usize = MAX_SEGMENTS * DESCRIPTOR_BYTES;
#[verus_verify]
const NEXT: u16 = 1;
#[verus_verify]
const WRITE: u16 = 2;
#[verus_verify]
const INDIRECT: u16 = 4;
#[verus_verify]
const NO_INTERRUPT: u16 = 1;

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub struct Broken;

#[verus_verify]
struct Descriptor {
    segment: Segment,
    flags: u16,
    next: u16,
}

#[verus_verify]
#[derive(Debug)]
pub struct Chain {
    pub head: u16,
    pub readable: Buffers,
    pub writable: Buffers,
}

// The guest addresses of a queue's three rings.
#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub struct Rings {
    pub descriptors: u64,
    pub available: u64,
    pub used: u64,
}

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub struct Queue {
    size: u16,
    enabled: bool,
    rings: Rings,
    next_available: u16,
    next_used: u16,
    in_flight: [bool; QUEUE_SIZE as usize],
}

verus! {

impl Rings {
    // Every address the device derives from a ring is below the ring's end.
    spec fn fit(self, size: u16) -> bool {
        &&& self.descriptors + size * DESCRIPTOR_BYTES <= u64::MAX
        &&& self.available + RING_ELEMENTS + size * 2 <= u64::MAX
        &&& self.used + RING_ELEMENTS + size * USED_ELEMENT_BYTES <= u64::MAX
    }
}

impl Queue {
    pub closed spec fn wf(self) -> bool {
        &&& 0 < self.size <= QUEUE_SIZE
        &&& self.enabled ==> self.rings.fit(self.size)
    }

    pub closed spec fn in_flight(self) -> Seq<bool> {
        self.in_flight@
    }

    pub closed spec fn limit(self) -> u16 {
        self.size
    }

    pub closed spec fn started(self) -> bool {
        self.enabled
    }

    pub const fn reset() -> (r: Self)
        ensures
            r.wf(),
            !r.started(),
            forall|head: int| 0 <= head < QUEUE_SIZE ==> !r.in_flight()[head],
    {
        Self {
            size: QUEUE_SIZE,
            enabled: false,
            rings: Rings { descriptors: 0, available: 0, used: 0 },
            next_available: 0,
            next_used: 0,
            in_flight: [false; QUEUE_SIZE as usize],
        }
    }

    pub fn size(&self) -> u16 {
        self.size
    }

    pub fn enabled(&self) -> (r: bool)
        ensures
            r == self.started(),
    {
        self.enabled
    }

    pub fn rings(&self) -> Rings {
        self.rings
    }

    // An enabled queue keeps the size and rings that were checked.
    pub fn resize(&mut self, size: u16)
        requires
            old(self).wf(),
        ensures
            final(self).wf(),
            old(self).started() ==> *final(self) == *old(self),
    {
        if !self.enabled && 0 < size && size <= QUEUE_SIZE && size & (size - 1) == 0 {
            self.size = size;
        }
    }

    pub fn place(&mut self, rings: Rings)
        requires
            old(self).wf(),
        ensures
            final(self).wf(),
            old(self).started() ==> *final(self) == *old(self),
    {
        if !self.enabled {
            self.rings = rings;
        }
    }

    pub fn enable(&mut self) -> (r: Result<(), Broken>)
        requires
            old(self).wf(),
        ensures
            final(self).wf(),
            r is Ok <==> final(self).started() || old(self).started(),
            final(self).in_flight() == old(self).in_flight(),
    {
        let (rings, size) = (self.rings, u64::from(self.size));
        assert(size * DESCRIPTOR_BYTES <= 0x1000 && size * USED_ELEMENT_BYTES <= 0x800)
            by (nonlinear_arith)
            requires
                size <= 0x100,
                DESCRIPTOR_BYTES == 16,
                USED_ELEMENT_BYTES == 8,
        ;
        if self.enabled {
            return Ok(());
        }
        if !ring_fits(rings.descriptors, 16, size * DESCRIPTOR_BYTES as u64)
            || !ring_fits(rings.available, 2, RING_ELEMENTS as u64 + size * 2)
            || !ring_fits(rings.used, 4, RING_ELEMENTS as u64 + size * USED_ELEMENT_BYTES as u64)
        {
            return Err(Broken);
        }
        self.enabled = true;
        Ok(())
    }

    // The next chain the driver published, whose head stays in flight until `finish`.
    pub fn take(&mut self, memory: &impl GuestMemory) -> (r: Result<Option<Chain>, Broken>)
        requires
            old(self).wf(),
        ensures
            final(self).wf(),
            final(self).limit() == old(self).limit(),
            final(self).started() == old(self).started(),
            r matches Ok(None) ==> *final(self) == *old(self),
            r matches Ok(Some(chain)) ==> {
                &&& chain.head < old(self).limit()
                &&& !old(self).in_flight()[chain.head as int]
                &&& final(self).in_flight() == old(self).in_flight().update(chain.head as int, true)
                &&& chain.readable.wf()
                &&& chain.writable.wf()
            },
    {
        if !self.enabled {
            return Ok(None);
        }
        let published = read_u16(memory, self.rings.available + RING_INDEX as u64)?;
        let waiting = published.wrapping_sub(self.next_available);
        if waiting == 0 {
            return Ok(None);
        }
        if waiting > self.size {
            return Err(Broken);
        }
        let slot = self.next_available % self.size;
        assert(slot * 2 + 2 <= self.size * 2) by (nonlinear_arith)
            requires
                slot < self.size,
        ;
        let head = read_u16(
            memory,
            self.rings.available + RING_ELEMENTS as u64 + u64::from(slot) * 2,
        )?;
        if head >= self.size || self.in_flight[head as usize] {
            return Err(Broken);
        }
        self.in_flight[head as usize] = true;
        self.next_available = self.next_available.wrapping_add(1);
        let chain = self.walk(memory, head)?;
        Ok(Some(chain))
    }

    fn walk(&self, memory: &impl GuestMemory, head: u16) -> (r: Result<Chain, Broken>)
        requires
            self.wf(),
            self.started(),
        ensures
            r matches Ok(chain) ==> {
                &&& chain.head == head
                &&& chain.readable.wf()
                &&& chain.writable.wf()
            },
    {
        let mut readable = Buffers::empty();
        let mut writable = Buffers::empty();
        let mut table = [0u8; TABLE_BYTES];
        let mut indirect: Option<usize> = None;
        let mut index = head;
        // One visit more than the segment limit admits the descriptor that names a full table.
        for _ in 0..MAX_SEGMENTS + 1
            invariant
                self.wf(),
                self.started(),
                readable.wf(),
                writable.wf(),
                indirect matches Some(entries) ==> entries <= MAX_SEGMENTS,
        {
            let descriptor = match indirect {
                Some(entries) => {
                    if index as usize >= entries {
                        return Err(Broken);
                    }
                    decode(&table, index as usize)
                },
                None => {
                    if index >= self.size {
                        return Err(Broken);
                    }
                    assert(index * 16 + 16 <= self.size * 16) by (nonlinear_arith)
                        requires
                            index < self.size,
                    ;
                    let mut raw = [0u8; DESCRIPTOR_BYTES];
                    let at = self.rings.descriptors + u64::from(index) * DESCRIPTOR_BYTES as u64;
                    if memory.read(at, &mut raw).is_err() {
                        return Err(Broken);
                    }
                    decode(&raw, 0)
                },
            };
            let (segment, flags) = (descriptor.segment, descriptor.flags);
            if flags & INDIRECT != 0 {
                let bytes = segment.bytes as usize;
                let entries = bytes / DESCRIPTOR_BYTES;
                if indirect.is_some() || flags & NEXT != 0 || entries == 0
                    || entries > MAX_SEGMENTS || bytes != entries * DESCRIPTOR_BYTES
                {
                    return Err(Broken);
                }
                if segment.address.checked_add(u64::from(segment.bytes)).is_none()
                    || memory.read(segment.address, &mut table[..bytes]).is_err()
                {
                    return Err(Broken);
                }
                indirect = Some(entries);
                index = 0;
                continue;
            }
            if segment.bytes == 0 {
                return Err(Broken);
            }
            let kept = if flags & WRITE != 0 {
                writable.push(segment)
            } else if writable.bytes() == 0 {
                readable.push(segment)
            } else {
                return Err(Broken);
            };
            if kept.is_err() {
                return Err(Broken);
            }
            if flags & NEXT == 0 {
                return Ok(Chain { head, readable, writable });
            }
            index = descriptor.next;
        }
        Err(Broken)
    }

    // Returns whether the driver wants an interrupt. Only a head in flight is finished.
    pub fn finish(&mut self, memory: &mut impl GuestMemory, head: u16, written: u32) -> (r:
        Result<bool, Broken>)
        requires
            old(self).wf(),
        ensures
            final(self).wf(),
            final(self).limit() == old(self).limit(),
            final(self).started() == old(self).started(),
            r is Ok ==> {
                &&& head < QUEUE_SIZE
                &&& old(self).in_flight()[head as int]
                &&& final(self).in_flight() == old(self).in_flight().update(head as int, false)
            },
    {
        if !self.enabled || head >= QUEUE_SIZE || !self.in_flight[head as usize] {
            return Err(Broken);
        }
        self.in_flight[head as usize] = false;
        let slot = self.next_used % self.size;
        assert(slot * 8 + 8 <= self.size * 8) by (nonlinear_arith)
            requires
                slot < self.size,
        ;
        let at = self.rings.used + RING_ELEMENTS as u64 + u64::from(slot) * USED_ELEMENT_BYTES as u64;
        let element = [
            head as u8,
            (head >> 8) as u8,
            0,
            0,
            written as u8,
            (written >> 8) as u8,
            (written >> 16) as u8,
            (written >> 24) as u8,
        ];
        write(memory, at, &element)?;
        self.next_used = self.next_used.wrapping_add(1);
        let next = [self.next_used as u8, (self.next_used >> 8) as u8];
        write(memory, self.rings.used + RING_INDEX as u64, &next)?;
        let flags = read_u16(memory, self.rings.available)?;
        Ok(flags & NO_INTERRUPT == 0)
    }
}

fn ring_fits(start: u64, alignment: u64, bytes: u64) -> (r: bool)
    requires
        alignment > 0,
    ensures
        r ==> start + bytes <= u64::MAX,
{
    start & (alignment - 1) == 0 && start.checked_add(bytes).is_some()
}

fn read_u16(memory: &impl GuestMemory, address: u64) -> (r: Result<u16, Broken>)
    requires
        address + 2 <= u64::MAX,
{
    let mut raw = [0u8; 2];
    match memory.read(address, &mut raw) {
        Ok(()) => Ok(u16::from(raw[0]) | u16::from(raw[1]) << 8),
        Err(_) => Err(Broken),
    }
}

fn write(memory: &mut impl GuestMemory, address: u64, bytes: &[u8]) -> (r: Result<(), Broken>)
    requires
        address + bytes.len() <= u64::MAX,
{
    match memory.write(address, bytes) {
        Ok(()) => Ok(()),
        Err(_) => Err(Broken),
    }
}

fn word(bytes: &[u8], at: usize) -> u32
    requires
        at + 4 <= bytes.len(),
{
    u32::from(bytes[at]) | u32::from(bytes[at + 1]) << 8 | u32::from(bytes[at + 2]) << 16
        | u32::from(bytes[at + 3]) << 24
}

fn decode(table: &[u8], index: usize) -> Descriptor
    requires
        index < MAX_SEGMENTS,
        (index + 1) * DESCRIPTOR_BYTES <= table.len(),
{
    let at = index * DESCRIPTOR_BYTES;
    let last = word(table, at + 12);
    Descriptor {
        segment: Segment {
            address: u64::from(word(table, at)) | u64::from(word(table, at + 4)) << 32,
            bytes: word(table, at + 8),
        },
        flags: last as u16,
        next: (last >> 16) as u16,
    }
}

} // verus!
