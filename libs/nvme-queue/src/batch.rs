#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus_spec, verus_verify};

use crate::{Capacity, Completion, proof};

#[verus_verify]
pub const READ_BATCH: usize = 32;

#[verus_verify]
#[derive(Debug)]
pub struct ReadBatch {
    pub(crate) capacity: Capacity,
    pub(crate) first_slot: u32,
    pub(crate) consumed: u32,
    pub(crate) first_id: u16,
    pub(crate) queue: u16,
    pub(crate) pending: u32,
}

#[verus_verify]
impl ReadBatch {
    #[verus_spec(r => ensures
        r.is_some() == (proof::entries(capacity) > READ_BATCH
            && first_slot < proof::entries(capacity) && queue != 0),
        r matches Some(batch) ==> proof::geometry(batch) == (capacity, first_slot,
            first_id, queue) && proof::consumed(batch) == 0,
        r matches Some(batch) ==> forall|index: u32|
            #[trigger] proof::pending_at(batch, index) == (index < READ_BATCH),
    )]
    pub const fn new(
        capacity: Capacity,
        first_slot: u32,
        first_id: u16,
        queue: u16,
    ) -> Option<Self> {
        let entries = capacity.entries();
        if entries <= READ_BATCH as u32 || first_slot >= entries || queue == 0 {
            return None;
        }
        proof! { proof::lemma_all_pending(); }
        Some(Self {
            capacity,
            first_slot,
            consumed: 0,
            first_id,
            queue,
            pending: u32::MAX,
        })
    }

    #[verus_spec(r => ensures
        r == proof::advance(proof::geometry(*self).1 as int, READ_BATCH as int,
            proof::entries(proof::geometry(*self).0) as int),
        r < proof::entries(proof::geometry(*self).0),
        r != proof::geometry(*self).1,
    )]
    pub const fn tail(&self) -> u32 {
        proof! { use_type_invariant(self); }
        let entries = self.capacity.entries();
        proof! { proof::lemma_advance(self.first_slot as int, READ_BATCH as int, entries as int); }
        (self.first_slot + READ_BATCH as u32) % entries
    }

    #[must_use = "a refused completion does not establish DMA quiescence"]
    #[verus_spec(r => ensures
        r == proof::can_accept(*old(self), entry),
        if r {
            proof::accepted_once(*old(self), entry, *final(self))
        } else {
            *final(self) == *old(self)
        },
    )]
    pub fn accept(&mut self, entry: Completion) -> bool {
        proof! { use_type_invariant(&*self); }
        let index = u32::from(entry.id.wrapping_sub(self.first_id));
        proof! { proof::lemma_command_index(self.first_id, entry.id); }
        if index >= READ_BATCH as u32 {
            return false;
        }
        let bit = 1_u32 << index;
        let head = u32::from(entry.submission_head);
        let entries = self.capacity.entries();
        let consumed = (head + entries - self.first_slot) % entries;
        if entry.submission_queue != self.queue
            || self.pending & bit == 0
            || head >= entries
            || consumed <= index
            || consumed < self.consumed
            || consumed > READ_BATCH as u32
        {
            return false;
        }
        let pending = self.pending & !bit;
        proof! {
            proof::lemma_clear_pending(self.pending, index);
            proof::lemma_head_distance(self.first_slot as int, head as int, entries as int);
            proof::lemma_accepted_batch(*self, entry, consumed, pending);
        }
        *self = Self {
            capacity: self.capacity,
            first_slot: self.first_slot,
            consumed,
            first_id: self.first_id,
            queue: self.queue,
            pending,
        };
        true
    }

    #[verus_spec(r => ensures
        r == (forall|index: u32| !#[trigger] proof::pending_at(*self, index)),
        r ==> proof::consumed(*self) == READ_BATCH,
    )]
    pub const fn complete(&self) -> bool {
        proof! {
            use_type_invariant(self);
            proof::lemma_complete(*self);
        }
        self.pending == 0
    }
}
