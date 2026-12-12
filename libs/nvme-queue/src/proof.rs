use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::{arithmetic::div_mod::lemma_fundamental_div_mod_converse_mod, prelude::*};

use crate::{Capacity, ReadBatch};
#[cfg(verus_only)]
use crate::{Completion, READ_BATCH};

verus! {

impl Capacity {
    #[verifier::type_invariant]
    pub(crate) open spec fn bounded(self) -> bool {
        2 <= self.entries <= 65536
    }
}

impl ReadBatch {
    #[verifier::type_invariant]
    pub(crate) open spec fn well_formed(self) -> bool {
        &&& entries(self.capacity) > READ_BATCH
        &&& self.first_slot < entries(self.capacity)
        &&& self.queue != 0
        &&& self.consumed <= READ_BATCH
        &&& forall|index: u32| self.consumed <= index < READ_BATCH
            ==> #[trigger] pending_at(self, index)
    }
}

pub open(crate) spec fn entries(capacity: Capacity) -> u32 {
    capacity.entries
}

pub open spec fn advance(start: int, steps: int, entries: int) -> int {
    (start + steps) % entries
}

pub open spec fn distance(start: int, head: int, entries: int) -> int {
    (head + entries - start) % entries
}

pub open spec fn command_index(first: u16, id: u16) -> int {
    (id - first) % 65536
}

pub open spec fn word(low: u8, high: u8) -> u16 {
    (low as u16) | ((high as u16) << 8u16)
}

pub open spec fn dword(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (word(a, b) as u32) | ((word(c, d) as u32) << 16u32)
}

pub open(crate) spec fn submission(entry: Completion) -> (u16, u16, u16) {
    (entry.submission_head, entry.submission_queue, entry.id)
}

pub open(crate) spec fn status(entry: Completion) -> (bool, u16) {
    (entry.phase, entry.status)
}

pub open(crate) spec fn result_word(entry: Completion) -> u32 {
    entry.result
}

pub open spec fn queue_pairs(result: u32) -> int {
    let submission = result % 65536 + 1;
    let completion = result / 65536 + 1;
    if submission < completion { submission } else { completion }
}

pub open(crate) spec fn geometry(batch: ReadBatch) -> (Capacity, u32, u16, u16) {
    (batch.capacity, batch.first_slot, batch.first_id, batch.queue)
}

pub open(crate) spec fn consumed(batch: ReadBatch) -> u32 {
    batch.consumed
}

pub open(crate) spec fn pending_at(batch: ReadBatch, index: u32) -> bool {
    pending_bit(batch.pending, index)
}

pub(crate) open spec fn pending_bit(pending: u32, index: u32) -> bool {
    index < READ_BATCH && pending & (1u32 << index) != 0
}

pub open spec fn can_accept(batch: ReadBatch, entry: Completion) -> bool {
    let (capacity, start, first_id, queue) = geometry(batch);
    let index = command_index(first_id, submission(entry).2);
    let through = distance(start as int, submission(entry).0 as int, entries(capacity) as int);
    &&& submission(entry).1 == queue
    &&& 0 <= index < READ_BATCH
    &&& pending_at(batch, index as u32)
    &&& submission(entry).0 < entries(capacity)
    &&& index < through <= READ_BATCH
    &&& consumed(batch) <= through
}

pub open spec fn accepted_once(before: ReadBatch, entry: Completion, after: ReadBatch) -> bool {
    let (capacity, start, first_id, _) = geometry(before);
    let index = command_index(first_id, submission(entry).2);
    &&& can_accept(before, entry)
    &&& geometry(after) == geometry(before)
    &&& consumed(before) <= consumed(after) <= READ_BATCH
    &&& index < consumed(after)
    &&& advance(start as int, consumed(after) as int, entries(capacity) as int)
        == submission(entry).0
    &&& forall|other: u32| #[trigger] pending_at(after, other)
        == (pending_at(before, other) && other != index)
}

pub(crate) proof fn lemma_advance(start: int, steps: int, entries: int)
    requires
        0 <= steps < entries,
        0 <= start < entries,
    ensures
        advance(start, steps, entries) == if start + steps < entries {
            start + steps
        } else {
            start + steps - entries
        },
{
    let end = start + steps;
    if end < entries {
        lemma_fundamental_div_mod_converse_mod(end, entries, 0, end);
    } else {
        lemma_fundamental_div_mod_converse_mod(end, entries, 1, end - entries);
    }
}

pub(crate) proof fn lemma_head_distance(start: int, head: int, entries: int)
    requires
        0 <= start < entries,
        0 <= head < entries,
    ensures
        advance(start, distance(start, head, entries), entries) == head,
{
    let offset = head + entries - start;
    let through = if head >= start { head - start } else { offset };
    let wraps = if head >= start { 1 } else { 0 };
    lemma_fundamental_div_mod_converse_mod(offset, entries, wraps, through);
    lemma_advance(start, through, entries);
}

pub(crate) proof fn lemma_command_index(first: u16, id: u16)
    ensures
        id.wrapping_sub(first) as int == command_index(first, id),
        0 <= command_index(first, id) < 65536,
{
    if id >= first {
        lemma_fundamental_div_mod_converse_mod(id - first, 65536, 0, id - first);
    } else {
        lemma_fundamental_div_mod_converse_mod(id - first, 65536, -1, id - first + 65536);
    }
}

pub(crate) proof fn lemma_queue_pair_fields(result: u32)
    ensures
        (result & 65535u32) as int == result % 65536,
        (result >> 16u32) as int == result / 65536,
        result / 65536 <= 65535,
{
    assert(result & 65535u32 == result % 65536u32) by (bit_vector);
    assert(result >> 16u32 == result / 65536u32) by (bit_vector);
    assert(result >> 16u32 <= 65535) by (bit_vector);
}

pub(crate) proof fn lemma_all_pending()
    ensures
        forall|index: u32| #[trigger] pending_bit(u32::MAX, index) == (index < READ_BATCH),
{
    assert forall|index: u32| #[trigger] pending_bit(u32::MAX, index) == (index < READ_BATCH) by {
        assert(index < 32 ==> 0xffff_ffffu32 & (1u32 << index) != 0) by (bit_vector);
    }
}

pub(crate) proof fn lemma_clear_pending(pending: u32, clear: u32)
    requires
        clear < READ_BATCH,
    ensures
        forall|index: u32| #[trigger] pending_bit(pending & !(1u32 << clear), index)
            == (pending_bit(pending, index) && index != clear),
{
    assert forall|index: u32| #[trigger] pending_bit(pending & !(1u32 << clear), index)
        == (pending_bit(pending, index) && index != clear) by {
        if index < READ_BATCH {
            assert(((pending & !(1u32 << clear)) & (1u32 << index) != 0)
                == (pending & (1u32 << index) != 0 && index != clear)) by (bit_vector)
                requires
                    index < 32,
                    clear < 32,
            ;
        }
    }
}

pub(crate) proof fn lemma_accepted_batch(
    before: ReadBatch,
    entry: Completion,
    consumed: u32,
    pending: u32,
)
    requires
        before.well_formed(),
        can_accept(before, entry),
        consumed == distance(before.first_slot as int, submission(entry).0 as int,
            entries(before.capacity) as int),
        advance(before.first_slot as int, consumed as int, entries(before.capacity) as int)
            == submission(entry).0,
        forall|index: u32| #[trigger] pending_bit(pending, index)
            == (pending_at(before, index)
                && index != command_index(before.first_id, submission(entry).2)),
    ensures
        (ReadBatch { consumed, pending, ..before }).well_formed(),
        accepted_once(before, entry, ReadBatch { consumed, pending, ..before }),
{
    let after = ReadBatch { consumed, pending, ..before };
    let accepted = command_index(before.first_id, submission(entry).2);
    assert forall|index: u32| #[trigger] pending_at(after, index)
        == (pending_at(before, index) && index != accepted) by {
        assert(pending_at(after, index) == pending_bit(pending, index));
    }
}

pub(crate) proof fn lemma_complete(batch: ReadBatch)
    requires
        batch.well_formed(),
    ensures
        (batch.pending == 0) == (forall|index: u32| !#[trigger] pending_at(batch, index)),
        batch.pending == 0 ==> consumed(batch) == READ_BATCH,
{
    if batch.pending == 0 {
        assert forall|index: u32| !#[trigger] pending_at(batch, index) by {
            assert(0u32 & (1u32 << index) == 0) by (bit_vector);
        }
        if batch.consumed < READ_BATCH {
            assert(pending_at(batch, batch.consumed));
        }
    } else {
        let pending = batch.pending;
        assert(pending >> 0u32 == pending) by (bit_vector);
        let index = lemma_pending_index(pending, 0);
        assert(pending_at(batch, index));
    }
}

proof fn lemma_pending_index(pending: u32, start: u32) -> (index: u32)
    requires
        start < READ_BATCH,
        pending >> start != 0,
    ensures
        pending_bit(pending, index),
    decreases READ_BATCH - start,
{
    if pending_bit(pending, start) {
        return start;
    }
    assert(start < 31 && pending >> ((start + 1) as u32) != 0) by (bit_vector)
        requires
            start < 32,
            pending >> start != 0,
            pending & (1u32 << start) == 0,
    ;
    lemma_pending_index(pending, (start + 1) as u32)
}

} // verus!
