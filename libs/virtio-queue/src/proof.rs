use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::{arithmetic::div_mod::lemma_fundamental_div_mod_converse_mod, prelude::*};

use crate::Used;
#[cfg(verus_only)]
use crate::{BLOCK_CHAIN, HEADER_BYTES, Kind, MAX_FRAME, MIN_FRAME, SECTOR_BYTES, SLOTS};

verus! {

pub open spec fn distance(first: u16, used: u16) -> int {
    (used - first) % 65536
}

pub(crate) proof fn lemma_distance(first: u16, used: u16)
    ensures
        used.wrapping_sub(first) == distance(first, used),
{
    if used >= first {
        lemma_fundamental_div_mod_converse_mod(used - first, 65536, 0, used - first);
    } else {
        lemma_fundamental_div_mod_converse_mod(used - first, 65536, -1, used - first + 65536);
    }
}

impl Used {
    pub open(crate) spec fn geometry(self) -> (u16, Kind) {
        (self.first, self.kind)
    }

    pub open(crate) spec fn pending(self, i: u32) -> bool {
        bit(self.pending, i)
    }
}

pub open spec fn bit(mask: u32, i: u32) -> bool {
    i < SLOTS && mask & (1u32 << i) != 0
}

pub open spec fn member(first: u16, slot: u16) -> u32 {
    ((slot + SLOTS - first % SLOTS) % (SLOTS as int)) as u32
}

pub open spec fn word(a: u8, b: u8, c: u8, d: u8) -> u32 {
    (a as u32) | ((b as u32) << 8u32) | ((c as u32) << 16u32) | ((d as u32) << 24u32)
}

pub open spec fn completion(batch: Used, entry: [u8; 8]) -> Option<(u16, usize)> {
    let head = word(entry[0], entry[1], entry[2], entry[3]);
    let bytes = word(entry[4], entry[5], entry[6], entry[7]);
    let (first, kind) = batch.geometry();
    let stride = if kind is Block { BLOCK_CHAIN as u32 } else { 1u32 };
    let slot = head / stride;
    let i = member(first, slot as u16);
    if slot >= SLOTS || head % stride != 0 || !batch.pending(i) {
        None
    } else {
        match kind {
            Kind::Block { reads } => {
                let data = if bit(reads, i) { SECTOR_BYTES } else { 0u32 };
                if bytes == 1 + data { Some((slot as u16, data as usize)) } else { None }
            },
            Kind::Receive if HEADER_BYTES + MIN_FRAME <= bytes <= HEADER_BYTES + MAX_FRAME =>
                Some((slot as u16, (bytes - HEADER_BYTES) as usize)),
            Kind::Transmit if bytes == 0 => Some((slot as u16, 0usize)),
            _ => None,
        }
    }
}

pub open spec fn accepted_once(before: Used, after: Used, slot: u16) -> bool {
    let first = before.geometry().0;
    let i = member(first, slot);
    &&& before.geometry() == after.geometry()
    &&& before.pending(i)
    &&& slot == first.wrapping_add(i as u16) % SLOTS
    &&& forall|j: u32| #[trigger] after.pending(j) == (before.pending(j) && j != i)
}

pub(crate) proof fn lemma_slot(first: u16, slot: u16)
    requires
        slot < SLOTS,
    ensures
        first.wrapping_add(member(first, slot) as u16) % SLOTS == slot,
{
    let i = member(first, slot) as u16;
    assert(first.wrapping_add(i) % 32u16 == slot) by (bit_vector)
        requires
            slot < 32,
            i == ((slot + 32 - first % 32) % 32) as u16,
    ;
}

pub(crate) proof fn lemma_initial(count: u16)
    requires
        count <= SLOTS,
    ensures
        0 < 1u64 << count <= 0x1_0000_0000,
        forall|i: u32| #[trigger] bit(((1u64 << count) - 1) as u32, i) == (i < count),
{
    assert(0 < 1u64 << count <= 0x1_0000_0000) by (bit_vector)
        requires
            count <= 32,
    ;
    assert forall|i: u32| #[trigger] bit(((1u64 << count) - 1) as u32, i) == (i < count) by {
        if i < SLOTS {
            assert(((((1u64 << count) - 1) as u32) & (1u32 << i) != 0) == (i < count as u32))
                by (bit_vector)
                requires
                    count <= 32,
                    i < 32,
            ;
        }
    }
}

pub(crate) proof fn lemma_remove(mask: u32, member: u16)
    requires
        member < SLOTS,
    ensures
        forall|i: u32| #[trigger] bit(mask & !(1u32 << member), i)
            == (bit(mask, i) && i != member),
{
    assert forall|i: u32| #[trigger] bit(mask & !(1u32 << member), i)
        == (bit(mask, i) && i != member) by {
        if i < SLOTS {
            assert((mask & !(1u32 << member) & (1u32 << i) != 0)
                == (mask & (1u32 << i) != 0 && i != member as u32)) by (bit_vector)
                requires
                    member < 32,
                    i < 32,
            ;
        }
    }
}

pub(crate) proof fn lemma_complete(batch: Used)
    ensures
        (batch.pending == 0) == (forall|i: u32| !#[trigger] batch.pending(i)),
{
    let mask = batch.pending;
    if mask == 0 {
        assert forall|i: u32| !#[trigger] batch.pending(i) by {
            assert(0u32 & (1u32 << i) == 0) by (bit_vector);
        }
    } else {
        assert(mask >> 0u32 == mask) by (bit_vector);
        let i = pending_bit(mask, 0);
        assert(batch.pending(i));
    }
}

proof fn pending_bit(mask: u32, start: u32) -> (i: u32)
    requires
        start < SLOTS,
        mask >> start != 0,
    ensures
        bit(mask, i),
    decreases SLOTS - start,
{
    if bit(mask, start) {
        return start;
    }
    assert(start < 31 && mask >> ((start + 1) as u32) != 0) by (bit_vector)
        requires
            start < 32,
            mask >> start != 0,
            mask & (1u32 << start) == 0,
    ;
    pending_bit(mask, (start + 1) as u32)
}

}
