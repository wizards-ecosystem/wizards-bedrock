use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::prelude::*;

use crate::{Completion, Cursor};
#[cfg(verus_only)]
use crate::{DESCRIPTOR_BYTES, DESCRIPTORS, DONE, MAX_FRAME_BYTES, MIN_FRAME_BYTES};

verus! {

pub open spec fn status_offset(index: int) -> int {
    index * DESCRIPTOR_BYTES + 12
}

impl Cursor {
    #[verifier::type_invariant]
    pub(crate) open spec fn leaves_one_free(self) -> bool {
        self.head < DESCRIPTORS && self.pending < DESCRIPTORS
    }

    pub open(crate) spec fn state(self) -> (usize, usize) {
        (self.head, self.pending)
    }

    pub open spec fn at(self, i: int) -> int {
        (self.state().0 + i) % (DESCRIPTORS as int)
    }

    pub open spec fn outstanding(self, index: usize) -> bool {
        exists|i: int| 0 <= i < self.state().1 && #[trigger] self.at(i) == index
    }
}

impl Completion {
    #[verifier::type_invariant]
    pub(crate) open spec fn finished(self) -> bool {
        self.index < DESCRIPTORS && self.status & DONE != 0
    }

    pub open(crate) spec fn fields(self) -> (usize, u8) {
        (self.index, self.status)
    }
}

pub open spec fn extends(before: Cursor, after: Cursor, count: usize) -> bool {
    &&& after.state().0 == before.state().0
    &&& after.state().1 == before.state().1 + count
    &&& after.state().1 < DESCRIPTORS
    &&& forall|i: int, j: int| 0 <= i < j < after.state().1
        ==> #[trigger] after.at(i) != #[trigger] after.at(j)
}

pub open spec fn retired_first(
    before: Cursor,
    after: Cursor,
    entry: Completion,
    status: u8,
) -> bool {
    &&& entry.fields() == (before.state().0, status)
    &&& status & DONE != 0
    &&& after.state().1 + 1 == before.state().1
    &&& !after.outstanding(entry.fields().0)
    &&& forall|i: int| 0 <= i <= after.state().1 ==> #[trigger] after.at(i) == before.at(i + 1)
}

pub open spec fn received(entry: Completion, fragmented: bool, result: [u8; 6]) -> Option<usize> {
    let length = (result[0] as usize) | ((result[1] as usize) << 8usize);
    if !fragmented && entry.fields().1 & 3 == 3 && result[5] == 0
        && MIN_FRAME_BYTES <= length <= MAX_FRAME_BYTES
    {
        Some(length)
    } else {
        None
    }
}

pub(crate) proof fn lemma_done_flags(status: u8)
    requires
        status & DONE != 0,
    ensures
        (status & 0x0f == DONE) == (status & 0x0e == 0),
        (status & 3 == 3) == (status & 2 != 0),
{
    assert((status & 0x0f == 1) == (status & 0x0e == 0)
        && (status & 3 == 3) == (status & 2 != 0)) by (bit_vector)
        requires
            status & 1 != 0,
    ;
}

}
