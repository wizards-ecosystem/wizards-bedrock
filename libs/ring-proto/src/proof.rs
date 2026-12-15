use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::prelude::*;

use crate::{Capacity, Drained, Queues, Ring, SharedLayout};

verus! {

pub open spec fn valid_words(words: Seq<usize>, count: int, bytes: usize) -> bool {
    &&& forall|i: int| 0 <= i < count ==> (#[trigger] words[i]) + 4 <= bytes
    &&& forall|i: int| 0 <= i < count ==> (#[trigger] words[i]) % 4 == 0
    &&& forall|i: int, j: int| 0 <= i < j < count ==>
        (#[trigger] words[i]) + 4 <= (#[trigger] words[j]) || words[j] + 4 <= words[i]
}

impl<const N: usize> SharedLayout<N> {
    #[verifier::type_invariant]
    pub(crate) open spec fn valid(self) -> bool {
        self.bytes > 0 && valid_words(self.publication_words@, N as int, self.bytes)
    }

    pub open(crate) spec fn size(self) -> usize {
        self.bytes
    }

    pub open(crate) spec fn words(self) -> Seq<usize> {
        self.publication_words@
    }
}

pub open spec fn payload(words: Seq<usize>, count: int, at: usize, len: usize) -> bool {
    forall|i: int| 0 <= i < count ==>
        (#[trigger] words[i]) + 4 <= at || at + len <= words[i]
}

pub open spec fn valid_capacity(n: u32) -> bool {
    0 < n <= 2147483648 && n & n.wrapping_sub(1) == 0
}

impl Capacity {
    #[verifier::type_invariant]
    pub(crate) open spec fn valid(self) -> bool {
        valid_capacity(self.0)
    }

    pub open(crate) spec fn count(self) -> u32 {
        self.0
    }
}

impl Ring {
    #[verifier::type_invariant]
    pub(crate) open spec fn valid(self) -> bool {
        self.used() <= self.capacity.count()
    }

    pub open(crate) spec fn size(self) -> Capacity {
        self.capacity
    }

    pub open(crate) spec fn first(self) -> u32 {
        self.head
    }

    pub open(crate) spec fn next(self) -> u32 {
        self.tail
    }

    pub open(crate) spec fn used(self) -> u32 {
        self.tail.wrapping_sub(self.head)
    }
}

pub open spec fn slot(counter: u32, size: Capacity) -> u32 {
    counter & size.count().wrapping_sub(1)
}

pub open spec fn fits(submission: Capacity, completion: Capacity) -> bool {
    2 * submission.count() <= completion.count()
}

impl Queues {
    #[verifier::type_invariant]
    pub(crate) open spec fn valid(self) -> bool {
        &&& fits(self.submission.capacity, self.completion.capacity)
        &&& self.has_room_for_reservations()
        &&& self.submission.tail.wrapping_sub(self.completion.tail) == self.reserved
    }

    pub open(crate) spec fn requests(self) -> Ring {
        self.submission
    }

    pub open(crate) spec fn replies(self) -> Ring {
        self.completion
    }

    pub open(crate) spec fn reservations(self) -> u32 {
        self.reserved
    }

    pub open spec fn has_room_for_reservations(self) -> bool {
        self.reservations() + self.replies().used() <= self.replies().size().count()
    }

    pub open spec fn can_submit(self) -> bool {
        &&& self.requests().used() < self.requests().size().count()
        &&& self.reservations() + self.replies().used() < self.replies().size().count()
    }

    pub open spec fn can_capture(self, words: [u32; 4]) -> bool {
        let cursor = self.requests().first();
        &&& self.has_room_for_reservations()
        &&& self.reservations() == 0
        &&& self.requests().next() == cursor
        &&& self.replies().next() == cursor
        &&& published(words, cursor)
    }

    pub open spec fn drained_at(self, cursor: u32) -> bool {
        &&& self.requests().first() == cursor
        &&& self.requests().next() == cursor
        &&& self.replies().first() == cursor
        &&& self.replies().next() == cursor
        &&& self.requests().used() == 0
        &&& self.replies().used() == 0
        &&& self.reservations() == 0
        &&& self.has_room_for_reservations()
    }
}

pub open spec fn published(words: [u32; 4], cursor: u32) -> bool {
    words[0] == cursor && words[1] == cursor && words[2] == cursor && words[3] == cursor
}

pub open spec fn geometry(pair: Queues, submission: Capacity, completion: Capacity) -> bool {
    pair.requests().size() == submission && pair.replies().size() == completion
}

impl Drained {
    #[verifier::type_invariant]
    pub(crate) open spec fn valid(self) -> bool {
        self.0.drained_at(self.cursor_value())
    }

    pub open(crate) spec fn pair(self) -> Queues {
        self.0
    }

    pub open spec fn cursor_value(self) -> u32 {
        self.pair().requests().first()
    }

    pub open spec fn captured(self, source: Queues, words: [u32; 4]) -> bool {
        &&& source.can_capture(words)
        &&& self.pair().drained_at(source.requests().first())
        &&& self.pair().can_submit()
        &&& self.pair().requests() == source.requests()
        &&& self.pair().replies().size() == source.replies().size()
        &&& self.pair().replies().next() == source.replies().next()
        &&& self.cursor_value().wrapping_sub(source.replies().first()) == source.replies().used()
    }

    pub open spec fn from_archive(
        self,
        submission: Capacity,
        completion: Capacity,
        cursor: u32,
    ) -> bool {
        &&& geometry(self.pair(), submission, completion)
        &&& self.pair().drained_at(cursor)
        &&& self.cursor_value() == cursor
    }
}

pub proof fn lemma_archive_round_trip(
    source: Queues,
    observed: [u32; 4],
    image: Drained,
    reopened: Drained,
    restored: Queues,
    words: [u32; 4],
)
    requires
        image.captured(source, observed),
        reopened.from_archive(
            source.requests().size(),
            source.replies().size(),
            image.cursor_value(),
        ),
        restored == reopened.pair(),
        published(words, reopened.cursor_value()),
    ensures
        reopened == image,
        restored == image.pair(),
        restored.drained_at(source.requests().first()),
        restored.can_submit(),
        restored.can_capture(words),
        words == observed,
{
    assert(words@ =~= observed@);
}

pub(crate) proof fn lemma_slot(counter: u32, mask: u32)
    ensures
        counter & mask <= mask,
{
    assert(counter & mask <= mask) by (bit_vector);
}

}
