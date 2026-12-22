#![no_std]
#![forbid(unsafe_code)]

pub mod proof;

#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

#[verus_verify]
pub const SLOTS: u16 = 32;
#[verus_verify]
pub const BLOCK_CHAIN: usize = 3;
#[verus_verify]
pub const STATUS_OK: u8 = 0;
#[verus_verify]
pub const SECTOR_BYTES: u32 = 512;
#[verus_verify]
pub const HEADER_BYTES: usize = 12;
#[verus_verify]
pub const DESCRIPTOR_BYTES: usize = 16;
#[verus_verify]
pub const RING_INDEX: usize = 2;
#[verus_verify]
pub const RING_ELEMENTS: usize = 4;
#[verus_verify]
pub const USED_ELEMENT_BYTES: usize = 8;
#[verus_verify]
pub const MIN_FRAME: usize = 14;
#[verus_verify]
pub const MAX_FRAME: usize = 1514;

#[verus_spec(r => ensures r == proof::word(a, b, c, d))]
fn word(a: u8, b: u8, c: u8, d: u8) -> u32 {
    u32::from(a) | (u32::from(b) << 8) | (u32::from(c) << 16) | (u32::from(d) << 24)
}

#[verus_spec(r =>
    ensures
        r.is_some() == (count <= SLOTS && proof::distance(first, used) <= count),
        r matches Some(ready) ==> ready == (proof::distance(first, used) == count),
)]
pub fn published(first: u16, count: u16, used: u16) -> Option<bool> {
    proof! {
        proof::lemma_distance(first, used);
    }
    let through = used.wrapping_sub(first);
    if count > SLOTS || through > count {
        return None;
    }
    Some(through == count)
}

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub enum Kind<'a> {
    Block {
        reads: u32,
        status: &'a [u8; SLOTS as usize],
    },
    Receive,
    Transmit,
}

#[verus_verify]
#[derive(Debug)]
pub struct Used<'a> {
    first: u16,
    count: u16,
    kind: Kind<'a>,
    pending: u32,
}

#[verus_verify]
impl<'a> Used<'a> {
    #[verus_spec(r =>
        ensures
            r.is_some() == (count <= SLOTS && (count > 0 || !(kind is Block))),
            r matches Some(batch) ==> batch.geometry() == (first, count, kind)
                && forall|i: u32| #[trigger] batch.pending(i) == (i < count),
    )]
    pub fn new(first: u16, count: u16, kind: Kind<'a>) -> Option<Self> {
        if count > SLOTS || (count == 0 && matches!(kind, Kind::Block { .. })) {
            return None;
        }
        proof! {
            proof::lemma_initial(count);
        }
        let pending = ((1u64 << count) - 1) as u32;
        Some(Self {
            first,
            count,
            kind,
            pending,
        })
    }

    #[verus_spec(r => ensures r == self.geometry().1)]
    pub fn count(&self) -> u16 {
        self.count
    }

    #[verus_spec(r =>
        ensures
            r == proof::completion(*old(self), entry),
            r.is_none() ==> *final(self) == *old(self),
            r matches Some((slot, _)) ==> proof::accepted_once(*old(self), *final(self), slot),
    )]
    pub fn accept(&mut self, entry: [u8; 8]) -> Option<(u16, usize)> {
        proof! { use_type_invariant(&*self); }
        let [a, b, c, d, e, f, g, h] = entry;
        let head = word(a, b, c, d);
        let bytes = word(e, f, g, h);
        let slot = match self.kind {
            Kind::Block { .. } => {
                if !head.is_multiple_of(BLOCK_CHAIN as u32) {
                    return None;
                }
                head / BLOCK_CHAIN as u32
            }
            _ => head,
        };
        if slot >= u32::from(SLOTS) {
            return None;
        }
        let slot = slot as u16;
        let member = (slot + SLOTS - self.first % SLOTS) % SLOTS;
        let bit = 1u32 << member;
        if self.pending & bit == 0 {
            return None;
        }
        let payload = match self.kind {
            Kind::Block { reads, status } => {
                let expected = if reads & bit != 0 {
                    SECTOR_BYTES + 1
                } else {
                    1
                };
                if bytes != expected || status[usize::from(slot)] != STATUS_OK {
                    return None;
                }
                bytes as usize - 1
            }
            Kind::Receive => {
                let written = bytes as usize;
                if !(HEADER_BYTES + MIN_FRAME..=HEADER_BYTES + MAX_FRAME).contains(&written) {
                    return None;
                }
                written - HEADER_BYTES
            }
            Kind::Transmit => {
                if bytes != 0 {
                    return None;
                }
                0
            }
        };
        proof! {
            proof::lemma_slot(self.first, slot);
            proof::lemma_remove(self.pending, member);
            proof::lemma_success(*self, slot);
        }
        self.pending &= !bit;
        Some((slot, payload))
    }

    #[verus_spec(r =>
        ensures
            r == (forall|i: u32| !#[trigger] self.pending(i)),
            r ==> forall|i: u32| i < self.geometry().1 ==> #[trigger] self.success(i),
    )]
    pub fn complete(&self) -> bool {
        proof! {
            use_type_invariant(self);
            proof::lemma_complete(*self);
        }
        self.pending == 0
    }
}
