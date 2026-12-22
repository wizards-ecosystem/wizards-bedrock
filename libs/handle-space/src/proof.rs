use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::prelude::*;

#[cfg(verus_only)]
use crate::Entry;
use crate::snapshot::Restoration;
#[cfg(verus_only)]
use crate::snapshot::{Allowed, Binding, Reference, Saved};
use crate::{Mixer, Slot};

verus! {

impl Mixer {
    #[verifier::type_invariant]
    pub(crate) open spec fn leaves_the_reserved_bits(self) -> bool {
        self.0 & 3 == 0
    }

    pub open(crate) spec fn spec_bits(self) -> u64 {
        self.0
    }
}

impl Slot {
    #[verifier::type_invariant]
    pub(crate) open spec fn fits_its_fields(self) -> bool {
        self.index < 0x4_0000 && self.generation < 0x1000_0000_0000
    }

    pub open(crate) spec fn spec_index(self) -> u32 {
        self.index
    }

    pub open(crate) spec fn spec_generation(self) -> u64 {
        self.generation
    }
}

// Handles, Table: a handle value is a function of the mixer, the slot and the generation.
pub open spec fn handle_value(index: u32, generation: u64, mixer: u64) -> u64 {
    ((((generation << 18u64) | index as u64) << 2u64) | 3) ^ mixer
}

// What a value names under a mixer, when its reserved bits and generation are well formed.
pub open spec fn decoded(value: u64, mixer: u64) -> Option<(u32, u64)> {
    let base = value ^ mixer;
    if base & 3 != 3 || (base >> 2u64) >> 18u64 >= 0x1000_0000_0000 {
        None
    } else {
        Some((((base >> 2u64) & 0x3_ffff) as u32, (base >> 2u64) >> 18u64))
    }
}

pub open spec fn translates_slot(
    index: u32,
    generation: u64,
    source: u64,
    target: u64,
    delta: u64,
) -> bool {
    let translated = handle_value(index, generation, source) ^ delta;
    &&& translated != 0
    &&& translated == handle_value(index, generation, target)
    &&& decoded(translated, target) == Some((index, generation))
}

pub open spec fn resolves(value: u64, mixer: u64, index: u32, entry: Entry) -> bool {
    match decoded(value, mixer) {
        Some((named, generation)) => named == index && entry == Entry::Live(generation),
        None => false,
    }
}

pub open spec fn keeps_resolution(
    value: u64,
    index: u32,
    entry: Entry,
    source: u64,
    target: u64,
    delta: u64,
) -> bool {
    let translated = value ^ delta;
    &&& decoded(translated, target) == decoded(value, source)
    &&& resolves(translated, target, index, entry) == resolves(value, source, index, entry)
    &&& match entry {
        Entry::Live(generation) => resolves(translated, target, index, entry)
            == (decoded(value, source) == Some((index, generation))),
        Entry::Free(_) | Entry::Moving(_) | Entry::Retired =>
            !resolves(translated, target, index, entry),
    }
}

pub(crate) proof fn lemma_rekey(source: u64, target: u64)
    requires
        source & 3 == 0,
        target & 3 == 0,
    ensures
        (source ^ target) & 3 == 0,
        forall|index: u32, generation: u64| index < crate::SLOTS && generation < 0x1000_0000_0000
            ==> #[trigger] translates_slot(index, generation, source, target, source ^ target),
        forall|value: u64, index: u32, entry: Entry| #[trigger] keeps_resolution(
            value, index, entry, source, target, source ^ target,
        ),
{
    assert((source ^ target) & 3 == 0) by (bit_vector)
        requires
            source & 3 == 0,
            target & 3 == 0,
    ;
    lemma_widths();
    assert forall|index: u32, generation: u64|
        index < crate::SLOTS && generation < 0x1000_0000_0000 implies
        #[trigger] translates_slot(index, generation, source, target, source ^ target) by {
        let base = (((generation << 18u64) | index as u64) << 2u64) | 3;
        assert((base ^ source) ^ (source ^ target) == base ^ target) by (bit_vector);
        lemma_value_decodes_to_its_slot(index, generation, target);
    }
    assert forall|value: u64, index: u32, entry: Entry| #[trigger] keeps_resolution(
        value, index, entry, source, target, source ^ target,
    ) by {
        assert((value ^ (source ^ target)) ^ target == value ^ source) by (bit_vector);
    }
}

// Handles, Table: a handle value decodes only under the mixer that issued it. Under that mixer it
// names its own slot, and two mixers give one slot two different values.
pub proof fn lemma_decodes_only_under_its_mixer(
    index: u32,
    generation: u64,
    mine: u64,
    theirs: u64,
)
    requires
        handle_value(index, generation, mine) == handle_value(index, generation, theirs),
    ensures
        mine == theirs,
{
    let low = index as u64;
    assert((((((generation << 18u64) | low) << 2u64) | 3) ^ mine) == (((((generation << 18u64)
        | low) << 2u64) | 3) ^ theirs) ==> mine == theirs) by (bit_vector);
}

// Handles, Table: a slot retires rather than repeat a generation.
pub open spec fn retires_rather_than_repeats(generation: u64, next: Entry) -> bool {
    if generation + 1 < 0x1000_0000_0000 {
        next == Entry::Free((generation + 1) as u64)
    } else {
        next == Entry::Retired
    }
}

// Memory objects, Seal: the renewed entry is live under the next generation, never the old one.
pub open spec fn renewable(generation: u64) -> bool {
    generation + 1 < 0x1000_0000_0000
}

pub open spec fn renews(generation: u64, issued: u64, next: Entry) -> bool {
    &&& renewable(generation)
    &&& issued == generation + 1
    &&& next == Entry::Live(issued)
    &&& next != Entry::Live(generation)
}

pub open spec fn quota_live(bits: u64) -> u32 {
    (bits % 0x1_0000_0000) as u32
}

pub open spec fn quota_reserved(bits: u64) -> u32 {
    (bits / 0x1_0000_0000) as u32
}

pub open spec fn charged_below(bits: u64, limit: usize) -> bool {
    quota_live(bits) + quota_reserved(bits) < limit
}

pub open spec fn corresponds(saved: Saved, restored: Binding) -> bool {
    &&& saved.held == restored.held
    &&& match restored.entry {
        Entry::Free(g) => saved.tag == 0 && saved.generation == g,
        Entry::Live(g) => saved.tag == 1 && saved.generation == g,
        Entry::Retired => saved.tag == 2 && saved.generation == 0,
        Entry::Moving(_) => false,
    }
}

pub open spec fn claimed(seen: u64, record: u8) -> bool {
    seen & (1u64 << (record as u64)) != 0
}

impl Restoration {
    #[verifier::type_invariant]
    pub(crate) open spec fn charged_prefix(self) -> bool {
        &&& self.next <= self.capacity
        &&& quota_live(self.counts) <= self.next
        &&& quota_reserved(self.counts) == 0
    }

    pub open(crate) spec fn starts(self, capacity: u32, allowed: Allowed) -> bool {
        &&& self.capacity == capacity && self.allowed == allowed
        &&& self.next == 0 && self.counts == 0 && self.seen == 0
        &&& !self.guest && !self.endpoint
    }

    pub open(crate) spec fn admits(self, reference: Reference, rights: u32) -> bool {
        match reference {
            Reference::Writable(record) => record < 64 && !claimed(self.seen, record)
                && rights & self.allowed.writable == rights,
            Reference::Sealed(index) => index < 64 && rights & self.allowed.sealed == rights,
            Reference::Guest => !self.guest && rights & self.allowed.guest == rights,
            Reference::Endpoint => !self.endpoint && rights & self.allowed.endpoint == rights,
        }
    }

    pub open(crate) spec fn accepts(self, index: u32, saved: Saved) -> bool {
        &&& index == self.next && index < self.capacity <= crate::SLOTS
        &&& saved.generation < 0x1000_0000_0000
        &&& match saved.held {
            Some((reference, rights)) => saved.tag == 1 && self.admits(reference, rights),
            None => saved.tag == 0 || (saved.tag == 2 && saved.generation == 0),
        }
    }

    pub open(crate) spec fn installed(self, next: Self, saved: Saved, result: Binding) -> bool {
        &&& corresponds(saved, result)
        &&& forall|source: Binding| #[trigger] corresponds(saved, source) ==> source == result
        &&& next.capacity == self.capacity && next.allowed == self.allowed
        &&& next.next == self.next + 1
        &&& quota_reserved(next.counts) == 0
        &&& quota_live(next.counts) == quota_live(self.counts)
            + if result.entry is Free { 0int } else { 1int }
        &&& forall|record: u8| record < 64 ==> #[trigger] claimed(next.seen, record)
            == (claimed(self.seen, record)
                || (result.held matches Some((Reference::Writable(primary), _))
                    && primary == record))
        &&& next.guest == (self.guest || (result.held matches Some((Reference::Guest, _))))
        &&& next.endpoint
            == (self.endpoint || (result.held matches Some((Reference::Endpoint, _))))
    }

    pub open(crate) spec fn finished(self) -> Option<u64> {
        if self.next == self.capacity { Some(self.counts) } else { None }
    }
}

pub(crate) proof fn lemma_claim_record(seen: u64, primary: u8)
    requires
        primary < 64,
    ensures
        forall|record: u8| record < 64 ==>
            #[trigger] claimed(seen | (1u64 << (primary as u64)), record)
                == (claimed(seen, record) || primary == record),
{
    assert forall|record: u8| record < 64 implies
        #[trigger] claimed(seen | (1u64 << (primary as u64)), record)
            == (claimed(seen, record) || primary == record) by {
        assert(((seen | (1u64 << (primary as u64))) & (1u64 << (record as u64)) != 0)
            == (seen & (1u64 << (record as u64)) != 0 || primary == record)) by (bit_vector)
            requires
                primary < 64,
                record < 64,
        ;
    }
}

pub(crate) proof fn lemma_widths()
    ensures
        crate::SLOTS == 0x4_0000,
        crate::GENERATIONS == 0x1000_0000_0000,
{
    assert(1u32 << 18u32 == 0x4_0000u32) by (bit_vector);
    assert(1u64 << 44u32 == 0x1000_0000_0000u64) by (bit_vector);
}

pub(crate) proof fn lemma_reserved_bits_clear(bits: u64)
    ensures
        (bits & !3u64) & 3 == 0,
{
    assert((bits & !3u64) & 3u64 == 0) by (bit_vector);
}

pub(crate) proof fn lemma_value_decodes_to_its_slot(index: u32, generation: u64, mixer: u64)
    requires
        index < 0x4_0000,
        generation < 0x1000_0000_0000,
        mixer & 3 == 0,
    ensures
        decoded(handle_value(index, generation, mixer), mixer) == Some((index, generation)),
        handle_value(index, generation, mixer) != 0,
{
    let low = index as u64;
    assert((((((generation << 18u64) | low) << 2u64) | 3) ^ mixer) ^ mixer == (((generation
        << 18u64) | low) << 2u64) | 3) by (bit_vector);
    assert(((((generation << 18u64) | low) << 2u64) | 3) & 3 == 3 && (((((generation << 18u64)
        | low) << 2u64) | 3) >> 2u64) >> 18u64 == generation && (((((generation << 18u64) | low)
        << 2u64) | 3) >> 2u64) & 0x3_ffff == low) by (bit_vector)
        requires
            low < 0x4_0000u64,
            generation < 0x1000_0000_0000u64,
    ;
    assert(((((generation << 18u64) | low) << 2u64) | 3) ^ mixer != 0) by (bit_vector)
        requires
            mixer & 3 == 0,
    ;
}

pub(crate) proof fn lemma_slot_from_value(value: u64, mixer: u64)
    ensures
        ((value ^ mixer) >> 2u64) & 0x3_ffff < 0x4_0000,
        (value ^ mixer) & 3 == 3 && ((value ^ mixer) >> 2u64) >> 18u64 < 0x1000_0000_0000
            ==> handle_value(
            (((value ^ mixer) >> 2u64) & 0x3_ffff) as u32,
            ((value ^ mixer) >> 2u64) >> 18u64,
            mixer,
        ) == value,
{
    let base = value ^ mixer;
    let low = (base >> 2u64) & 0x3_ffff;
    assert(((value ^ mixer) >> 2u64) & 0x3_ffff < 0x4_0000u64) by (bit_vector);
    if base & 3 == 3 && (base >> 2u64) >> 18u64 < 0x1000_0000_0000 {
        assert(low as u32 as u64 == low);
        assert(((((((value ^ mixer) >> 2u64) >> 18u64) << 18u64) | (((value ^ mixer) >> 2u64)
            & 0x3_ffff)) << 2u64 | 3) ^ mixer == value) by (bit_vector)
            requires
                (value ^ mixer) & 3 == 3,
                ((value ^ mixer) >> 2u64) >> 18u64 < 0x1000_0000_0000u64,
        ;
    }
}

pub(crate) proof fn lemma_quota_halves(bits: u64)
    ensures
        bits >> 32u64 == bits / 0x1_0000_0000,
        bits as u32 == (bits % 0x1_0000_0000) as u32,
        1u64 << 32u64 == 0x1_0000_0000,
{
    assert(bits as u32 == (bits % 0x1_0000_0000u64) as u32) by (bit_vector);
    assert(bits >> 32u64 == bits / 0x1_0000_0000u64) by (bit_vector);
    assert(1u64 << 32u64 == 0x1_0000_0000u64) by (bit_vector);
}

} // verus!
