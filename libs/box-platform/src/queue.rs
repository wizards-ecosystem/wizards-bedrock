use virtio_queue::{DESCRIPTOR_BYTES, RING_ELEMENTS, RING_INDEX, USED_ELEMENT_BYTES};
#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_verify};

use crate::GuestMemory;
use crate::buffers::{Buffers, MAX_SEGMENTS, Segment};

#[verus_verify]
pub(crate) const QUEUE_SIZE: u16 = 256;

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
pub(crate) struct Broken;

#[verus_verify]
struct Descriptor {
    segment: Segment,
    flags: u16,
    next: u16,
}

#[verus_verify]
#[derive(Debug)]
pub(crate) struct Chain {
    pub(crate) head: u16,
    pub(crate) readable: Buffers,
    pub(crate) writable: Buffers,
}

// The guest addresses of a queue's three rings.
#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rings {
    pub(crate) descriptors: u64,
    pub(crate) available: u64,
    pub(crate) used: u64,
}

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub(crate) struct Queue {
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
    pub(crate) closed spec fn wf(self) -> bool {
        &&& 0 < self.size <= QUEUE_SIZE
        &&& self.enabled ==> self.rings.fit(self.size)
    }

    pub(crate) closed spec fn in_flight(self) -> Seq<bool> {
        self.in_flight@
    }

    pub(crate) closed spec fn limit(self) -> u16 {
        self.size
    }

    pub(crate) closed spec fn started(self) -> bool {
        self.enabled
    }

    pub(crate) const fn reset() -> (r: Self)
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

    pub(crate) fn size(&self) -> u16 {
        self.size
    }

    pub(crate) fn enabled(&self) -> (r: bool)
        ensures
            r == self.started(),
    {
        self.enabled
    }

    pub(crate) fn rings(&self) -> Rings {
        self.rings
    }

    // An enabled queue keeps the size and rings that were checked.
    pub(crate) fn resize(&mut self, size: u16)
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

    pub(crate) fn place(&mut self, rings: Rings)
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

    pub(crate) fn enable(&mut self) -> (r: Result<(), Broken>)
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
    pub(crate) fn take(&mut self, memory: &impl GuestMemory) -> (r: Result<Option<Chain>, Broken>)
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
        let mut table = [[0u8; DESCRIPTOR_BYTES]; MAX_SEGMENTS];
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
            let raw = match indirect {
                Some(entries) => {
                    if index as usize >= entries {
                        return Err(Broken);
                    }
                    table[index as usize]
                },
                None => {
                    if index >= self.size {
                        return Err(Broken);
                    }
                    assert(index * 16 + 16 <= self.size * 16) by (nonlinear_arith)
                        requires
                            index < self.size,
                    ;
                    read_descriptor(
                        memory,
                        self.rings.descriptors + u64::from(index) * DESCRIPTOR_BYTES as u64,
                    )?
                },
            };
            let descriptor = decode(raw);
            let (segment, flags) = (descriptor.segment, descriptor.flags);
            if flags & INDIRECT != 0 {
                let bytes = segment.bytes as usize;
                let entries = bytes / DESCRIPTOR_BYTES;
                if indirect.is_some() || flags & NEXT != 0 || entries == 0
                    || entries > MAX_SEGMENTS || bytes != entries * DESCRIPTOR_BYTES
                {
                    return Err(Broken);
                }
                read_table(memory, segment.address, bytes, &mut table)?;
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
    pub(crate) fn finish(&mut self, memory: &mut impl GuestMemory, head: u16, written: u32) -> (r:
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
        write_used(
            memory,
            self.rings.used + RING_ELEMENTS as u64 + u64::from(slot) * USED_ELEMENT_BYTES as u64,
            head,
            written,
        )?;
        self.next_used = self.next_used.wrapping_add(1);
        write_u16(memory, self.rings.used + RING_INDEX as u64, self.next_used)?;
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

// Guest memory holds whatever the guest put there, so nothing is promised of what these return.
#[verifier::external_body]
fn read_u16(memory: &impl GuestMemory, address: u64) -> Result<u16, Broken>
    requires
        address + 2 <= u64::MAX,
{
    let mut raw = [0; 2];
    memory.read(address, &mut raw).map_err(|_| Broken)?;
    Ok(u16::from_le_bytes(raw))
}

#[verifier::external_body]
fn read_descriptor(memory: &impl GuestMemory, address: u64) -> Result<
    [u8; DESCRIPTOR_BYTES],
    Broken,
>
    requires
        address + DESCRIPTOR_BYTES <= u64::MAX,
{
    let mut raw = [0; DESCRIPTOR_BYTES];
    memory.read(address, &mut raw).map_err(|_| Broken)?;
    Ok(raw)
}

#[verifier::external_body]
fn read_table(
    memory: &impl GuestMemory,
    address: u64,
    bytes: usize,
    table: &mut [[u8; DESCRIPTOR_BYTES]; MAX_SEGMENTS],
) -> Result<(), Broken>
    requires
        bytes <= MAX_SEGMENTS * DESCRIPTOR_BYTES,
{
    memory.read(address, &mut table.as_flattened_mut()[..bytes]).map_err(|_| Broken)
}

#[verifier::external_body]
fn decode(raw: [u8; DESCRIPTOR_BYTES]) -> Descriptor {
    let raw = u128::from_le_bytes(raw);
    Descriptor {
        segment: Segment { address: raw as u64, bytes: (raw >> 64) as u32 },
        flags: (raw >> 96) as u16,
        next: (raw >> 112) as u16,
    }
}

#[verifier::external_body]
fn write_u16(memory: &mut impl GuestMemory, address: u64, value: u16) -> Result<(), Broken>
    requires
        address + 2 <= u64::MAX,
{
    memory.write(address, &value.to_le_bytes()).map_err(|_| Broken)
}

#[verifier::external_body]
fn write_used(memory: &mut impl GuestMemory, address: u64, head: u16, written: u32) -> Result<
    (),
    Broken,
>
    requires
        address + USED_ELEMENT_BYTES <= u64::MAX,
{
    let mut element = [0; USED_ELEMENT_BYTES];
    element[..4].copy_from_slice(&u32::from(head).to_le_bytes());
    element[4..].copy_from_slice(&written.to_le_bytes());
    memory.write(address, &element).map_err(|_| Broken)
}

} // verus!
