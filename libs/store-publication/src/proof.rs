use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::prelude::*;

#[cfg(verus_only)]
use crate::recovery::Record;
#[cfg(verus_only)]
use crate::{
    Action, BLOCK_BYTES, CHECKSUM, Commit, Corrupt, FIRST_BLOCK, Header, Initial, MAGIC, Recovery,
    Selection, Stage,
};
use crate::{Allocation, Head, Stream};
#[cfg(verus_only)]
use vstd::bytes::spec_u64_from_le_bytes;

verus! {

impl Stream {
    pub open(crate) spec fn length(self) -> u64 { self.len }

    pub open(crate) spec fn expected(self) -> [u8; 32] { self.digest }

    pub open(crate) spec fn prefix(self) -> u64 { self.covered }

    #[verifier::type_invariant]
    pub(crate) open spec fn aligned(self) -> bool {
        &&& self.covered <= self.len
        &&& self.covered < self.len ==> self.covered % (BLOCK_BYTES as u64) == 0
    }
}

impl Head {
    #[verifier::type_invariant]
    pub(crate) open spec fn well_formed(self) -> bool {
        valid(self.header) && (self.retire ==> self.header.tail == FIRST_BLOCK)
    }
}

impl Allocation {
    #[verifier::type_invariant]
    pub(crate) open spec fn contained(self) -> bool {
        FIRST_BLOCK <= self.floor <= self.tail <= self.limit
    }
}

pub open spec fn valid(h: Header) -> bool {
    &&& 1 <= h.generation
    &&& FIRST_BLOCK <= h.tail
    &&& h.generation == 1 ==> h.tail == FIRST_BLOCK
    &&& if h.tail == FIRST_BLOCK { h.index == 0 } else { FIRST_BLOCK <= h.index < h.tail }
}

pub open(crate) spec fn header(h: Head) -> Header {
    h.header
}

pub open(crate) spec fn retiring(h: Head) -> bool {
    h.retire
}

pub open spec fn zero(bytes: Seq<u8>) -> bool {
    forall|i: int| 0 <= i < bytes.len() ==> #[trigger] bytes[i] == 0
}

pub open spec fn equal(a: Seq<u8>, b: Seq<u8>) -> bool {
    &&& a.len() == b.len()
    &&& forall|i: int| 0 <= i < a.len() ==> #[trigger] a[i] == #[trigger] b[i]
}

pub open spec fn intact(block: &[u8; BLOCK_BYTES], seal: [u8; 32]) -> bool {
    equal(block@[CHECKSUM as int..], seal@)
}

pub open spec fn admissible(block: &[u8; BLOCK_BYTES], slot: u64, blocks: u64) -> bool {
    let generation = spec_u64_from_le_bytes(block@[8..16]);
    &&& equal(block@[..8], MAGIC@)
    &&& generation % 2 == slot
    &&& spec_u64_from_le_bytes(block@[16..24]) == blocks
    &&& spec_u64_from_le_bytes(block@[24..32]) <= blocks
    &&& spec_u64_from_le_bytes(block@[96..104]) == 0 ==> zero(block@[104..136])
    &&& generation == 1 ==> zero(block@[64..96])
    &&& zero_padding(block, 136)
}

pub(crate) open spec fn decoded(record: Record, block: &[u8; BLOCK_BYTES], seal: [u8; 32]) -> bool {
    &&& record.header.generation == spec_u64_from_le_bytes(block@[8..16])
    &&& record.header.tail == spec_u64_from_le_bytes(block@[24..32])
    &&& record.header.owner@ == block@[32..64]
    &&& record.header.index == spec_u64_from_le_bytes(block@[96..104])
    &&& record.parent@ == block@[64..96]
    &&& record.index_hash@ == block@[104..136]
    &&& record.seal == seal
}

pub(crate) open spec fn linked(current: Record, old: Record) -> bool {
    &&& equal(current.parent@, old.seal@)
    &&& recoverable(current.header, Some(old.header))
}

pub(crate) open spec fn represents(
    root: Option<Record>,
    block: &[u8; BLOCK_BYTES],
    seal: [u8; 32],
) -> bool {
    &&& root.is_some() == intact(block, seal)
    &&& root matches Some(record) ==> decoded(record, block, seal)
}

pub open(crate) spec fn begins_recovery(
    first: Recovery,
    block: &[u8; BLOCK_BYTES],
    seal: [u8; 32],
    blocks: u64,
) -> bool {
    &&& first.blank == zero(block@)
    &&& first.blocks == blocks
    &&& represents(first.even, block, seal)
}

pub open(crate) spec fn finished_recovery(
    first: Recovery,
    block: &[u8; BLOCK_BYTES],
    seal: [u8; 32],
    r: Result<Selection, Corrupt>,
) -> bool {
    if intact(block, seal) && !admissible(block, 1, first.blocks) {
        r.is_err()
    } else {
        exists|odd: Option<Record>| {
            &&& #[trigger] represents(odd, block, seal)
            &&& resolved(first, odd, block, r)
        }
    }
}

pub(crate) open spec fn active_root(s: Selection, current: Record, old: Option<Header>) -> bool {
    match s {
        Selection::Current { head, index_hash, seal } => {
            &&& selected(head, current.header, old)
            &&& index_hash == current.index_hash
            &&& seal == current.seal
        },
        Selection::Initial(_) => false,
    }
}

pub(crate) open spec fn resolved(
    first: Recovery,
    odd: Option<Record>,
    block: &[u8; BLOCK_BYTES],
    r: Result<Selection, Corrupt>,
) -> bool {
    match (first.even, odd) {
        (Some(a), Some(b)) => {
            &&& r.is_ok() == (linked(a, b) || linked(b, a))
            &&& r matches Ok(s) ==> {
                ||| linked(a, b) && active_root(s, a, Some(b.header))
                ||| linked(b, a) && active_root(s, b, Some(a.header))
            }
        },
        (Some(root), None) | (None, Some(root)) => {
            &&& r.is_ok() == recoverable(root.header, None)
            &&& r matches Ok(s) ==> active_root(s, root, None)
        },
        (None, None) => {
            &&& r.is_ok() == (first.blank && zero_padding(block, 64))
            &&& r matches Ok(s) ==> match s {
                Selection::Initial(fragment) => initial_fields(fragment, block),
                _ => false,
            }
        },
    }
}

pub open spec fn zero_padding(block: &[u8; BLOCK_BYTES], start: usize) -> bool {
    forall|i: int| start <= i < CHECKSUM ==> #[trigger] block@[i] == 0
}

pub open(crate) spec fn initial_fields(fragment: Initial, block: &[u8; BLOCK_BYTES]) -> bool {
    &&& fragment.header@ == block@[..64]
    &&& fragment.seal@ == block@[CHECKSUM as int..]
}

pub open(crate) spec fn blank(fragment: Initial) -> bool {
    zero(fragment.header@) && zero(fragment.seal@)
}

pub open(crate) spec fn initial_matches(fragment: Initial, expected: &[u8; BLOCK_BYTES]) -> bool {
    ||| blank(fragment)
    ||| equal(fragment.header@, expected@[..64]) && zero(fragment.seal@)
    ||| equal(fragment.seal@, expected@[CHECKSUM as int..]) && zero(fragment.header@)
}

pub open spec fn same_owner(a: Header, b: Header) -> bool {
    equal(a.owner@, b.owner@)
}

pub open spec fn recoverable(h: Header, previous: Option<Header>) -> bool {
    &&& valid(h)
    &&& match previous {
        None => true,
        Some(old) => {
            &&& valid(old)
            &&& h.generation == old.generation + 1
            &&& if !same_owner(h, old) {
                h.tail == FIRST_BLOCK
            } else {
                (h.tail == FIRST_BLOCK && old.tail == FIRST_BLOCK)
                    || old.tail <= h.index < h.tail
            }
        },
    }
}

pub open spec fn selected(head: Head, h: Header, previous: Option<Header>) -> bool {
    &&& header(head) == h
    &&& retiring(head) == match previous {
        Some(old) => !same_owner(h, old),
        None => h.generation > 1 && h.tail == FIRST_BLOCK,
    }
}

pub open spec fn can_publish(old: Head, owner: [u8; 32], tail: u64, index: u64) -> bool {
    &&& header(old).generation < u64::MAX
    &&& retiring(old) ==> tail == FIRST_BLOCK
    &&& recoverable(Header {
        generation: (header(old).generation + 1) as u64,
        owner,
        tail,
        index,
    }, Some(header(old)))
}

pub open(crate) spec fn proposed(c: Commit) -> Header {
    c.head.header
}

pub open(crate) spec fn begins_successor(
    c: Commit,
    old: Head,
    owner: [u8; 32],
    tail: u64,
    index: u64,
) -> bool {
    &&& c.stage is Data
    &&& proposed(c).generation == header(old).generation + 1
    &&& proposed(c).owner == owner
    &&& proposed(c).tail == tail
    &&& proposed(c).index == index
    &&& recoverable(proposed(c), Some(header(old)))
    &&& selected(c.head, proposed(c), Some(header(old)))
    &&& retiring(old) ==> tail == FIRST_BLOCK
}

pub open(crate) spec fn begins_initial(c: Commit, owner: [u8; 32]) -> bool {
    &&& c.stage is Data
    &&& proposed(c) == Header { generation: 1, owner, tail: FIRST_BLOCK, index: 0 }
    &&& !retiring(c.head)
}

pub open(crate) spec fn publication_order(c: Commit, action: Action) -> bool {
    match action {
        Action::Flush(next) => {
            &&& next.head == c.head
            &&& ((c.stage is Data && next.stage is Write)
                || (c.stage is Root && next.stage is Durable))
        },
        Action::Write(slot, next) => {
            &&& c.stage is Write
            &&& slot == proposed(c).generation % 2
            &&& next.head == c.head
            &&& next.stage is Root
        },
        Action::Acknowledge(head) => c.stage is Durable && head == c.head,
    }
}

pub open spec fn follows(completed: Action, next: Action) -> bool {
    match completed {
        Action::Flush(c) => publication_order(c, next),
        Action::Write(_, c) => publication_order(c, next),
        Action::Acknowledge(_) => false,
    }
}

pub(crate) proof fn lemma_barriers(begin: Commit, a: Action, b: Action, c: Action, d: Action)
    requires
        begin.stage is Data,
        publication_order(begin, a),
        follows(a, b),
        follows(b, c),
        follows(c, d),
    ensures
        a is Flush,
        b is Write,
        b matches Action::Write(slot, _) ==> slot == proposed(begin).generation % 2,
        c is Flush,
        d == Action::Acknowledge(begin.head),
{
}

pub open(crate) spec fn begins_allocation(head: Head, a: Allocation, limit: u64) -> bool {
    &&& !retiring(head)
    &&& a.floor == header(head).tail
    &&& a.tail == a.floor
    &&& a.limit == limit
}

pub(crate) proof fn lemma_retire_before_reuse(
    old: Header,
    current: Header,
    before: Head,
    next: Commit,
    allocation: Allocation,
    limit: u64,
)
    requires
        recoverable(current, Some(old)),
        !same_owner(current, old),
        selected(before, current, Some(old)) || selected(before, current, None),
        begins_successor(next, before, proposed(next).owner, proposed(next).tail,
            proposed(next).index),
    ensures
        !begins_allocation(before, allocation, limit),
        proposed(next).generation % 2 == old.generation % 2,
        proposed(next).tail == FIRST_BLOCK,
        proposed(next).index == 0,
        begins_allocation(next.head, allocation, limit) ==> same_owner(current, proposed(next)),
{
}

pub open(crate) spec fn tail(a: Allocation) -> u64 {
    a.tail
}

pub open(crate) spec fn fits(a: Allocation, blocks: u64) -> bool {
    a.tail + blocks <= a.limit
}

pub open(crate) spec fn private_block(a: Allocation, block: u64) -> bool {
    a.floor <= block < a.tail
}

pub open(crate) spec fn reserved(a: Allocation, next: Allocation, start: u64, blocks: u64) -> bool {
    &&& a.floor == next.floor
    &&& a.limit == next.limit
    &&& start == a.tail
    &&& a.floor <= start <= start + blocks == next.tail <= a.limit
}

pub open spec fn replacement(a: Allocation, next: Allocation, block: u64, at: u64) -> bool {
    &&& private_block(next, at)
    &&& if private_block(a, block) {
        next == a && at == block
    } else {
        reserved(a, next, at, 1)
    }
}

pub open spec fn sparse(block: u64, hash: [u8; 32]) -> bool {
    block == 0 && forall|i: int| 0 <= i < 32 ==> #[trigger] hash@[i] == 0
}

}
