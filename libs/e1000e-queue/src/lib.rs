#![no_std]
#![forbid(unsafe_code)]

pub mod proof;

#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

#[verus_verify]
pub const DESCRIPTORS: usize = 64;
#[verus_verify]
pub const DESCRIPTOR_BYTES: usize = 16;
#[verus_verify]
pub const MAX_FRAME_BYTES: usize = 1514;
#[verus_verify]
pub const MIN_FRAME_BYTES: usize = 60;
#[verus_verify]
pub const DONE: u8 = 1;

#[verus_spec(r => ensures r == (status & DONE != 0))]
pub fn done(status: u8) -> bool {
    status & DONE != 0
}

#[verus_spec(r =>
    ensures
        r.is_some() == (tail < DESCRIPTORS),
        r matches Some(offset) ==> offset == proof::status_offset(
            (tail + DESCRIPTORS - 1) % (DESCRIPTORS as int),
        ) && offset < DESCRIPTORS * DESCRIPTOR_BYTES,
)]
pub fn last_status(tail: u32) -> Option<usize> {
    if tail >= DESCRIPTORS as u32 {
        return None;
    }
    let index = (tail as usize + DESCRIPTORS - 1) % DESCRIPTORS;
    Some(index * DESCRIPTOR_BYTES + 12)
}

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub struct Cursor {
    head: usize,
    pending: usize,
}

#[verus_verify]
#[derive(Debug)]
pub struct Completion {
    index: usize,
    status: u8,
}

#[verus_verify]
impl Cursor {
    #[verus_spec(ensures Self::EMPTY.state() == (0usize, 0usize))]
    pub const EMPTY: Self = Self {
        head: 0,
        pending: 0,
    };

    #[verus_spec(r =>
        ensures
            r == self.at(self.state().1 as int),
            r < DESCRIPTORS,
    )]
    pub fn tail(self) -> u32 {
        proof! { use_type_invariant(&self); }
        ((self.head + self.pending) % DESCRIPTORS) as u32
    }

    #[verus_spec(r =>
        ensures
            r.is_some() == (0 < count && self.state().1 + count < DESCRIPTORS),
            r matches Some(next) ==> proof::extends(self, next, count),
    )]
    pub fn post(self, count: usize) -> Option<Self> {
        proof! { use_type_invariant(&self); }
        if count == 0 || count >= DESCRIPTORS - self.pending {
            return None;
        }
        Some(Self {
            head: self.head,
            pending: self.pending + count,
        })
    }

    #[verus_spec(r =>
        ensures
            r.is_some() == (self.state().1 + member < DESCRIPTORS - 1),
            r matches Some(index) ==> index == self.at(self.state().1 + member)
                && index < DESCRIPTORS && !self.outstanding(index),
    )]
    pub fn available(self, member: usize) -> Option<usize> {
        proof! { use_type_invariant(&self); }
        if member >= DESCRIPTORS - 1 - self.pending {
            return None;
        }
        Some((self.head + self.pending + member) % DESCRIPTORS)
    }

    #[verus_spec(r =>
        ensures
            r.is_none() == (self.state().1 == 0),
            r matches Some(offset) ==> offset == proof::status_offset(self.state().0 as int)
                && offset < DESCRIPTORS * DESCRIPTOR_BYTES,
    )]
    pub fn front_status(self) -> Option<usize> {
        proof! { use_type_invariant(&self); }
        if self.pending == 0 {
            return None;
        }
        Some(self.head * DESCRIPTOR_BYTES + 12)
    }

    #[verus_spec(r =>
        ensures
            r.is_some() == (self.state().1 > 0 && status & DONE != 0),
            r matches Some((next, entry)) ==> proof::retired_first(self, next, entry, status),
    )]
    pub fn retire(self, status: u8) -> Option<(Self, Completion)> {
        proof! { use_type_invariant(&self); }
        if self.pending == 0 || !done(status) {
            return None;
        }
        let next = Self {
            head: (self.head + 1) % DESCRIPTORS,
            pending: self.pending - 1,
        };
        let entry = Completion {
            index: self.head,
            status,
        };
        Some((next, entry))
    }
}

#[verus_verify]
impl Completion {
    #[verus_spec(r => ensures r == self.fields().0, r < DESCRIPTORS)]
    pub fn index(&self) -> usize {
        proof! { use_type_invariant(self); }
        self.index
    }

    #[verus_spec(r => ensures r == (self.fields().1 & 0x0f == DONE))]
    pub fn transmitted(self) -> bool {
        proof! {
            use_type_invariant(&self);
            proof::lemma_done_flags(self.status);
        }
        self.status & 0x0e == 0
    }

    #[verus_spec(r =>
        ensures
            *final(fragmented) == (self.fields().1 & 2 == 0),
            r == proof::received(self, *old(fragmented), result),
            r matches Some(n) ==> MIN_FRAME_BYTES <= n <= MAX_FRAME_BYTES,
    )]
    pub fn received(self, fragmented: &mut bool, result: [u8; 6]) -> Option<usize> {
        proof! {
            use_type_invariant(&self);
            proof::lemma_done_flags(self.status);
        }
        let length = usize::from(result[0]) | (usize::from(result[1]) << 8);
        let previous = *fragmented;
        *fragmented = self.status & 2 == 0;
        if previous
            || *fragmented
            || result[5] != 0
            || !(MIN_FRAME_BYTES..=MAX_FRAME_BYTES).contains(&length)
        {
            return None;
        }
        Some(length)
    }
}
