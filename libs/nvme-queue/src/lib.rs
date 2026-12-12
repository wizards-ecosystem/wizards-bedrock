#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod batch;
pub mod proof;

pub use batch::{READ_BATCH, ReadBatch};

#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

#[verus_verify]
pub const SUBMISSION_ENTRY_BYTES: usize = 64;

#[verus_verify]
pub const COMPLETION_ENTRY_BYTES: usize = 16;

// One entry always stays unused because equal head and tail means empty.
#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Capacity {
    pub(crate) entries: u32,
}

#[verus_verify]
impl Capacity {
    const MIN_ENTRIES: u32 = 2;

    const MAX_ENTRIES: u32 = 65536;

    #[verus_spec(r => ensures
        r.is_some() == (2 <= entries <= 65536),
        r matches Some(capacity) ==> proof::entries(capacity) == entries,
    )]
    pub const fn new(entries: u32) -> Option<Self> {
        if entries < Self::MIN_ENTRIES || entries > Self::MAX_ENTRIES {
            return None;
        }
        Some(Self { entries })
    }

    #[verus_spec(r => ensures
        r == proof::entries(self), 2 <= r <= 65536,
    )]
    pub const fn entries(self) -> u32 {
        proof! { use_type_invariant(self); }
        self.entries
    }

    #[verus_spec(r => ensures r + 1 == proof::entries(self))]
    pub const fn as_zero_based(self) -> u32 {
        self.entries() - 1
    }

    #[verus_spec(r => ensures r == proof::entries(self) * SUBMISSION_ENTRY_BYTES)]
    pub const fn submission_bytes(self) -> u64 {
        self.entries() as u64 * SUBMISSION_ENTRY_BYTES as u64
    }

    #[verus_spec(r => ensures r == proof::entries(self) * COMPLETION_ENTRY_BYTES)]
    pub const fn completion_bytes(self) -> u64 {
        self.entries() as u64 * COMPLETION_ENTRY_BYTES as u64
    }

    #[verus_spec(r => ensures
        r.is_some() == (index < proof::entries(self)),
        r matches Some(next) ==> next < proof::entries(self)
            && next == proof::advance(index as int, 1, proof::entries(self) as int),
    )]
    pub const fn next(self, index: u32) -> Option<u32> {
        let entries = self.entries();
        if index >= entries {
            return None;
        }
        proof! { proof::lemma_advance(index as int, 1, entries as int); }
        if index + 1 == entries {
            Some(0)
        } else {
            Some(index + 1)
        }
    }

    #[verus_spec(r => ensures
        r.is_some() == (head < proof::entries(self) && tail < proof::entries(self)),
        r matches Some(room) ==> room == (proof::advance(tail as int, 1,
            proof::entries(self) as int) != head),
    )]
    pub const fn has_room(self, head: u32, tail: u32) -> Option<bool> {
        if head >= self.entries() {
            return None;
        }
        match Self::next(self, tail) {
            Some(next) => Some(next != head),
            None => None,
        }
    }
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Completion {
    pub(crate) result: u32,
    pub submission_head: u16,
    pub submission_queue: u16,
    pub id: u16,
    pub phase: bool,
    pub status: u16,
}

#[verus_verify]
impl Completion {
    #[verus_spec(r => ensures
        proof::result_word(r) == proof::dword(bytes[0], bytes[1], bytes[2], bytes[3]),
        proof::submission(r) == (
            proof::word(bytes[8], bytes[9]),
            proof::word(bytes[10], bytes[11]),
            proof::word(bytes[12], bytes[13]),
        ),
        proof::status(r) == (bytes[14] & 1 != 0, proof::word(bytes[14], bytes[15]) >> 1u16),
    )]
    pub const fn from_bytes(bytes: [u8; COMPLETION_ENTRY_BYTES]) -> Self {
        let result_low = word(bytes[0], bytes[1]) as u32;
        let result_high = word(bytes[2], bytes[3]) as u32;
        let flags = word(bytes[14], bytes[15]);
        Self {
            result: result_low | (result_high << 16),
            submission_head: word(bytes[8], bytes[9]),
            submission_queue: word(bytes[10], bytes[11]),
            id: word(bytes[12], bytes[13]),
            phase: bytes[14] & 1 != 0,
            status: flags >> 1,
        }
    }

    #[verus_spec(r => ensures r == {
        let (head, seen_queue, id) = proof::submission(self);
        seen_queue == queue && id == command && head < proof::entries(capacity)
            && head == published_tail
    })]
    pub const fn matches_submission(
        self,
        queue: u16,
        command: u16,
        published_tail: u32,
        capacity: Capacity,
    ) -> bool {
        self.submission_queue == queue
            && self.id == command
            && (self.submission_head as u32) < capacity.entries()
            && self.submission_head as u32 == published_tail
    }

    #[verus_spec(r => ensures r == (proof::status(self).1 == 0))]
    pub const fn is_success(self) -> bool {
        self.status == 0
    }

    #[verus_spec(r => ensures
        r == proof::queue_pairs(proof::result_word(self)),
        1 <= r <= 65536,
    )]
    pub const fn allocated_queue_pairs(self) -> u32 {
        let result = self.result;
        proof! { proof::lemma_queue_pair_fields(result); }
        let submission = (result & u16::MAX as u32) + 1;
        let completion = (result >> 16) + 1;
        if submission < completion {
            submission
        } else {
            completion
        }
    }
}

#[verus_spec(r => ensures r == proof::word(low, high))]
const fn word(low: u8, high: u8) -> u16 {
    low as u16 | ((high as u16) << 8)
}
