#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

#[cfg_attr(verus_only, verifier::external)]
mod fmt;
pub mod proof;

#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

#[verus_verify]
const PUBLICATION_WORD_BYTES: usize = 4;

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SharedLayoutError {
    Empty,
    PublicationRangeOverflow(usize),
    PublicationOutOfBounds(usize),
    PublicationMisaligned(usize),
    PublicationOverlap { first: usize, second: usize },
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SharedLayout<const WORDS: usize> {
    bytes: usize,
    publication_words: [usize; WORDS],
}

#[verus_verify]
impl<const WORDS: usize> SharedLayout<WORDS> {
    #[verus_spec(r => ensures r == self.size())]
    pub const fn bytes(self) -> usize {
        self.bytes
    }
}

verus! {

impl<const WORDS: usize> SharedLayout<WORDS> {
    pub const fn new(
        bytes: usize,
        publication_words: [usize; WORDS],
    ) -> (r: Result<Self, SharedLayoutError>)
        ensures
            r matches Ok(layout) ==> layout.size() == bytes
                && layout.words() == publication_words@
                && proof::valid_words(layout.words(), WORDS as int, bytes),
    {
        if bytes == 0 {
            return Err(SharedLayoutError::Empty);
        }

        let mut index = 0;
        while index < WORDS
            invariant
                bytes > 0,
                index <= WORDS,
                proof::valid_words(publication_words@, index as int, bytes),
            decreases WORDS - index,
        {
            let at = publication_words[index];
            let Some(end) = at.checked_add(PUBLICATION_WORD_BYTES) else {
                return Err(SharedLayoutError::PublicationRangeOverflow(at));
            };
            if end > bytes {
                return Err(SharedLayoutError::PublicationOutOfBounds(at));
            }
            if !at.is_multiple_of(PUBLICATION_WORD_BYTES) {
                return Err(SharedLayoutError::PublicationMisaligned(at));
            }

            let mut earlier = 0;
            while earlier < index
                invariant
                    earlier <= index < WORDS,
                    proof::valid_words(publication_words@, index as int, bytes),
                    forall|i: int| 0 <= i < earlier ==>
                        (#[trigger] publication_words@[i]) + 4 <= at
                            || end <= publication_words@[i],
                decreases index - earlier,
            {
                let first = publication_words[earlier];
                let first_end = first + PUBLICATION_WORD_BYTES;
                if at < first_end && first < end {
                    return Err(SharedLayoutError::PublicationOverlap { first, second: at });
                }
                earlier += 1;
            }
            index += 1;
        }

        Ok(Self {
            bytes,
            publication_words,
        })
    }

    pub const fn contains_publication_word(self, at: usize) -> (r: bool)
        ensures
            r == (exists|i: int| 0 <= i < WORDS && self.words()[i] == at),
    {
        let mut index = 0;
        while index < WORDS
            invariant
                index <= WORDS,
                forall|i: int| 0 <= i < index ==> self.words()[i] != at,
            decreases WORDS - index,
        {
            if self.publication_words[index] == at {
                proof { assert(self.words()[index as int] == at); }
                return true;
            }
            index += 1;
        }
        false
    }

    pub const fn contains_payload(self, at: usize, length: usize) -> (r: bool)
        ensures
            r == (at + length <= self.size()
                && proof::payload(self.words(), WORDS as int, at, length)),
    {
        let Some(end) = at.checked_add(length) else {
            return false;
        };
        if end > self.bytes {
            return false;
        }

        let mut index = 0;
        while index < WORDS
            invariant
                index <= WORDS,
                end == at + length <= self.size(),
                proof::payload(self.words(), index as int, at, length),
            decreases WORDS - index,
        {
            proof { use_type_invariant(self); }
            let word = self.publication_words[index];
            proof { assert(self.words()[index as int] == word); }
            let word_end = word + PUBLICATION_WORD_BYTES;
            if at < word_end && word < end {
                return false;
            }
            index += 1;
        }
        true
    }
}

}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CapacityError {
    NotAPowerOfTwo(u32),
    TooLarge(u32),
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Capacity(u32);

#[verus_verify]
impl Capacity {
    // Half the counter range, so `tail - head` is always a count.
    pub const MAX: u32 = 0x8000_0000;

    #[verus_spec(r => ensures
        r.is_ok() == proof::valid_capacity(entries),
        r matches Ok(size) ==> size.count() == entries,
    )]
    pub const fn new(entries: u32) -> Result<Self, CapacityError> {
        if entries == 0 || entries & (entries - 1) != 0 {
            return Err(CapacityError::NotAPowerOfTwo(entries));
        }
        if entries > Self::MAX {
            return Err(CapacityError::TooLarge(entries));
        }
        Ok(Self(entries))
    }

    #[verus_spec(r => ensures r == self.count(), proof::valid_capacity(r))]
    pub const fn entries(self) -> u32 {
        proof! { use_type_invariant(self); }
        self.0
    }

    #[verus_spec(r => ensures r + 1 == self.count())]
    pub const fn mask(self) -> u32 {
        self.entries() - 1
    }

    #[verus_spec(r => ensures
        r == proof::slot(counter, self),
        r < self.count(),
    )]
    const fn slot(self, counter: u32) -> usize {
        let mask = self.mask();
        proof! { proof::lemma_slot(counter, mask); }
        (counter & mask) as usize
    }
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ring {
    capacity: Capacity,
    head: u32,
    tail: u32,
}

#[verus_verify]
impl Ring {
    #[verus_spec(r => ensures r.size() == capacity, r.first() == 0, r.next() == 0)]
    pub const fn new(capacity: Capacity) -> Self {
        Self::at(capacity, 0)
    }

    #[verus_spec(r => ensures r.size() == capacity, r.first() == cursor, r.next() == cursor)]
    const fn at(capacity: Capacity, cursor: u32) -> Self {
        Self {
            capacity,
            head: cursor,
            tail: cursor,
        }
    }

    #[verus_spec(r => ensures r == self.used(), r <= self.size().count())]
    pub const fn occupied(&self) -> u32 {
        proof! { use_type_invariant(self); }
        self.tail.wrapping_sub(self.head)
    }

    #[verus_spec(r => ensures r == (self.first() == self.next()))]
    pub const fn is_empty(&self) -> bool {
        self.head == self.tail
    }

    #[verus_spec(r => ensures r == (self.used() == self.size().count()))]
    pub const fn is_full(&self) -> bool {
        self.occupied() == self.capacity.entries()
    }

    #[verus_spec(r => ensures r == self.size())]
    pub const fn capacity(&self) -> Capacity {
        self.capacity
    }

    #[verus_spec(r => ensures
        r.is_some() == (old(self).used() < old(self).size().count()),
        r matches Some(slot) ==> slot == proof::slot(old(self).next(), old(self).size())
            && slot < old(self).size().count()
            && final(self).used() == old(self).used() + 1
            && final(self).next() == old(self).next().wrapping_add(1)
            && final(self).first() == old(self).first()
            && final(self).size() == old(self).size(),
        r.is_none() ==> *final(self) == *old(self),
    )]
    const fn produce(&mut self) -> Option<usize> {
        proof! { use_type_invariant(&*self); }
        if self.is_full() {
            return None;
        }
        let slot = self.capacity.slot(self.tail);
        self.tail = self.tail.wrapping_add(1);
        Some(slot)
    }

    #[verus_spec(r => ensures
        r.is_some() == (old(self).used() > 0),
        r matches Some(slot) ==> slot == proof::slot(old(self).first(), old(self).size())
            && slot < old(self).size().count()
            && final(self).used() + 1 == old(self).used()
            && final(self).first() == old(self).first().wrapping_add(1)
            && final(self).next() == old(self).next()
            && final(self).size() == old(self).size(),
        r.is_none() ==> *final(self) == *old(self),
    )]
    const fn consume(&mut self) -> Option<usize> {
        proof! { use_type_invariant(&*self); }
        if self.is_empty() {
            return None;
        }
        let slot = self.capacity.slot(self.head);
        self.head = self.head.wrapping_add(1);
        Some(slot)
    }

    #[verus_spec(r => ensures r == self.first())]
    pub const fn head(&self) -> u32 {
        self.head
    }

    #[verus_spec(r => ensures r == self.next())]
    pub const fn tail(&self) -> u32 {
        self.tail
    }
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PairError {
    CompletionTooSmall { submission: u32, completion: u32 },
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Queues {
    submission: Ring,
    completion: Ring,
    reserved: u32,
}

#[verus_verify]
impl Queues {
    #[verus_spec(r => ensures
        r.is_ok() == proof::fits(submission, completion),
        r matches Ok(pair) ==> proof::geometry(pair, submission, completion)
            && pair.drained_at(cursor),
    )]
    pub const fn drained(
        submission: Capacity,
        completion: Capacity,
        cursor: u32,
    ) -> Result<Self, PairError> {
        if (completion.entries() as u64) < (submission.entries() as u64) * 2 {
            return Err(PairError::CompletionTooSmall {
                submission: submission.entries(),
                completion: completion.entries(),
            });
        }
        Ok(Self {
            submission: Ring::at(submission, cursor),
            completion: Ring::at(completion, cursor),
            reserved: 0,
        })
    }

    #[verus_spec(r => ensures
        r.is_ok() == proof::fits(submission, completion),
        r matches Ok(pair) ==> proof::geometry(pair, submission, completion)
            && pair.drained_at(0),
    )]
    pub const fn new(submission: Capacity, completion: Capacity) -> Result<Self, PairError> {
        Self::drained(submission, completion, 0)
    }

    #[verus_spec(r => ensures
        r.is_some() == old(self).can_submit(),
        r matches Some(slot) ==> slot < old(self).requests().size().count()
            && slot == proof::slot(old(self).requests().next(), old(self).requests().size())
            && final(self).requests().next() == old(self).requests().next().wrapping_add(1)
            && final(self).requests().first() == old(self).requests().first()
            && final(self).requests().size() == old(self).requests().size()
            && final(self).replies() == old(self).replies()
            && final(self).reservations() == old(self).reservations() + 1,
        r.is_none() ==> *final(self) == *old(self),
    )]
    pub const fn submit(&mut self) -> Option<usize> {
        proof! { use_type_invariant(&*self); }
        if self.reserved + self.completion.occupied() >= self.completion.capacity().entries() {
            return None;
        }
        let mut submission = self.submission;
        let slot = submission.produce();
        if slot.is_some() {
            *self = Self {
                submission,
                completion: self.completion,
                reserved: self.reserved + 1,
            };
        }
        slot
    }

    #[verus_spec(r => ensures
        r.is_some() == (old(self).requests().used() > 0),
        r matches Some(slot) ==> slot < old(self).requests().size().count()
            && slot == proof::slot(old(self).requests().first(), old(self).requests().size())
            && final(self).requests().first() == old(self).requests().first().wrapping_add(1)
            && final(self).requests().next() == old(self).requests().next()
            && final(self).requests().size() == old(self).requests().size()
            && final(self).replies() == old(self).replies()
            && final(self).reservations() == old(self).reservations(),
        r.is_none() ==> *final(self) == *old(self),
    )]
    pub const fn take(&mut self) -> Option<usize> {
        proof! { use_type_invariant(&*self); }
        let mut submission = self.submission;
        let slot = submission.consume();
        self.submission = submission;
        slot
    }

    // Every operation, cancelled ones included, must post exactly one.
    #[verus_spec(r => ensures
        r.is_some() == (old(self).reservations() > 0),
        r matches Some(slot) ==> slot < old(self).replies().size().count()
            && slot == proof::slot(old(self).replies().next(), old(self).replies().size())
            && final(self).replies().next() == old(self).replies().next().wrapping_add(1)
            && final(self).replies().first() == old(self).replies().first()
            && final(self).replies().size() == old(self).replies().size()
            && final(self).requests() == old(self).requests()
            && final(self).reservations() + 1 == old(self).reservations(),
        r.is_none() ==> *final(self) == *old(self),
    )]
    pub const fn complete(&mut self) -> Option<usize> {
        proof! { use_type_invariant(&*self); }
        if self.reserved == 0 {
            return None;
        }
        let mut completion = self.completion;
        let slot = completion.produce();
        if slot.is_some() {
            *self = Self {
                submission: self.submission,
                completion,
                reserved: self.reserved - 1,
            };
        }
        slot
    }

    #[verus_spec(r => ensures
        r == {
            let asked = claimed_head.wrapping_sub(old(self).replies().first());
            if asked <= old(self).replies().used() { asked } else { 0u32 }
        },
        r == 0 ==> *final(self) == *old(self),
        r > 0 ==> final(self).replies().first() == claimed_head,
        final(self).replies().used() + r == old(self).replies().used(),
        final(self).replies().next() == old(self).replies().next(),
        final(self).replies().size() == old(self).replies().size(),
        final(self).requests() == old(self).requests(),
        final(self).reservations() == old(self).reservations(),
    )]
    pub const fn reap_up_to(&mut self, claimed_head: u32) -> u32 {
        proof! { use_type_invariant(&*self); }
        let asked = claimed_head.wrapping_sub(self.completion.head());
        if asked > self.completion.occupied() {
            return 0;
        }
        self.completion.head = claimed_head;
        asked
    }

    #[verus_spec(r => ensures r == self.reservations())]
    pub const fn outstanding(&self) -> u32 {
        self.reserved
    }

    #[verus_spec(r => ensures *r == self.requests())]
    pub const fn submissions(&self) -> &Ring {
        &self.submission
    }

    #[verus_spec(r => ensures *r == self.replies())]
    pub const fn completions(&self) -> &Ring {
        &self.completion
    }

    #[verus_spec(r => ensures r == self.has_room_for_reservations(), r)]
    pub const fn is_consistent(&self) -> bool {
        proof! { use_type_invariant(self); }
        (self.reserved as u64) + (self.completion.occupied() as u64)
            <= self.completion.capacity().entries() as u64
    }

    #[verus_spec(r => ensures
        r.is_some() == self.can_capture(words),
        r matches Some(image) ==> image.captured(*self, words),
    )]
    pub const fn capture(&self, words: [u32; 4]) -> Option<Drained> {
        let cursor = self.submission.head();
        if !self.is_consistent()
            || self.outstanding() != 0
            || !self.submission.is_empty()
            || self.completion.tail() != cursor
            || words[0] != cursor
            || words[1] != cursor
            || words[2] != cursor
            || words[3] != cursor
        {
            return None;
        }
        let mut pair = *self;
        pair.reap_up_to(cursor);
        if !pair.completion.is_empty() {
            return None;
        }
        proof! {
            use_type_invariant(pair.submission.capacity);
            use_type_invariant(pair.completion.capacity);
        }
        Some(Drained(pair))
    }
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Drained(Queues);

#[verus_verify]
impl Drained {
    #[verus_spec(r => ensures
        r.is_ok() == proof::fits(submission, completion),
        r matches Ok(image) ==> image.from_archive(submission, completion, cursor),
    )]
    pub const fn new(
        submission: Capacity,
        completion: Capacity,
        cursor: u32,
    ) -> Result<Self, PairError> {
        match Queues::drained(submission, completion, cursor) {
            Ok(pair) => Ok(Self(pair)),
            Err(error) => Err(error),
        }
    }

    #[verus_spec(r => ensures r == self.cursor_value())]
    pub const fn cursor(self) -> u32 {
        self.0.submission.head()
    }

    #[verus_spec(r => ensures
        r.0 == self.pair(),
        r.0.drained_at(self.cursor_value()),
        r.0.can_submit(),
        r.0.can_capture(r.1),
        proof::published(r.1, self.cursor_value()),
    )]
    pub const fn restore(self) -> (Queues, [u32; 4]) {
        proof! {
            use_type_invariant(self);
            use_type_invariant(self.0.submission.capacity);
            use_type_invariant(self.0.completion.capacity);
        }
        (self.0, [self.cursor(); 4])
    }
}
