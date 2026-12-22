#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

use crate::archive::PAGE;
use crate::{Extent, ObjectState};

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Access {
    Read,
    Write,
    Execute,
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Origin {
    Object(ObjectState),
    Initializer,
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Restore {
    Copy(ObjectState),
    ShareRead,
    CopyOnWrite,
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum PageSource {
    Object(u32),
    Alias(u32),
    Private,
}

#[verus_verify]
impl PageSource {
    #[verus_spec(r =>
        ensures
            r.is_some() == crate::proof::mapped_page_admitted(self, address, extent, available),
            r matches Some(offset) ==> crate::proof::mapped_page_offset(
                self, address, extent, available, offset,
            ),
    )]
    pub fn offset(self, address: u64, extent: Extent, available: u32) -> Option<u64> {
        let page = address / PAGE as u64;
        if !address.is_multiple_of(PAGE as u64) || page < extent.first() || page >= extent.end() {
            return None;
        }
        let first = match self {
            Self::Object(first) | Self::Alias(first) => first,
            Self::Private => 0,
        };
        let remaining = available.checked_sub(first)?;
        let relative = page - extent.first();
        if relative >= u64::from(remaining) {
            return None;
        }
        Some((u64::from(first) + relative) * PAGE as u64)
    }
}

#[verus_spec(r =>
    ensures
        r == crate::proof::snapshot_mapping(state, access, first, pages, available),
)]
pub fn admits(state: ObjectState, access: Access, first: u32, pages: u64, available: u32) -> bool {
    if pages == 0 || first >= available || pages > u64::from(available - first) {
        return false;
    }
    match access {
        Access::Read => true,
        Access::Write => matches!(state, ObjectState::Writable),
        Access::Execute => matches!(state, ObjectState::SealedExec),
    }
}

#[verus_verify]
impl Origin {
    // `alone` says that nothing but this mapping refers to the object. Its one page then restores
    // as a page of its own, and any other object keeps its state.
    #[verus_spec(r =>
        ensures
            match r {
                Origin::Initializer => alone && state == ObjectState::Writable,
                Origin::Object(kept) => kept == state,
            },
            crate::proof::snapshot_mapping(state, access, first, pages, available)
                ==> crate::proof::restorable_mapping(
                    r, crate::proof::snapshot_seal(r), access, first, pages, available,
                ),
    )]
    pub fn captured(
        state: ObjectState,
        access: Access,
        first: u32,
        pages: u64,
        available: u32,
        alone: bool,
    ) -> Self {
        if alone
            && matches!((state, access), (ObjectState::Writable, Access::Write))
            && first == 0
            && pages == 1
            && available == 1
        {
            Self::Initializer
        } else {
            Self::Object(state)
        }
    }

    #[verus_spec(r =>
        ensures
            r == crate::proof::snapshot_seal(self),
            r != ObjectState::Writable,
    )]
    pub fn seal(self) -> ObjectState {
        match self {
            Self::Object(ObjectState::SealedExec) => ObjectState::SealedExec,
            _ => ObjectState::SealedRead,
        }
    }

    #[verus_spec(r =>
        ensures
            r.is_some() == crate::proof::restorable_mapping(
                self, stored, access, first, pages, available,
            ),
            match r {
                Some(plan) => crate::proof::restore_is_private_or_sealed(
                    self, stored, access, colours_match, plan,
                ),
                None => true,
            },
    )]
    pub fn restore(
        self,
        stored: ObjectState,
        access: Access,
        first: u32,
        pages: u64,
        available: u32,
        colours_match: bool,
    ) -> Option<Restore> {
        if !matches!(
            (self.seal(), stored),
            (ObjectState::SealedRead, ObjectState::SealedRead)
                | (ObjectState::SealedExec, ObjectState::SealedExec)
        ) {
            return None;
        }
        match self {
            Self::Object(state) => {
                if !admits(state, access, first, pages, available) {
                    return None;
                }
                if colours_match && matches!(state, ObjectState::SealedRead) {
                    Some(Restore::ShareRead)
                } else {
                    Some(Restore::Copy(state))
                }
            }
            Self::Initializer => {
                if first != 0 || pages != 1 || available != 1 || !matches!(access, Access::Write) {
                    return None;
                }
                if colours_match {
                    Some(Restore::CopyOnWrite)
                } else {
                    Some(Restore::Copy(ObjectState::Writable))
                }
            }
        }
    }
}

#[verus_verify]
pub const CHUNK: usize = 512;

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub struct Sealed(pub(crate) ObjectState);

#[verus_verify]
#[derive(Debug)]
pub struct Comparison {
    pub(crate) consumed: u64,
    pub(crate) chunks: u64,
}

#[verus_verify]
impl Sealed {
    #[verus_spec(r =>
        ensures
            r.is_some() == (wanted == recorded && state != ObjectState::Writable),
            r matches Some(seal) ==> seal.spec_state() == state,
    )]
    pub fn at(wanted: Extent, recorded: Extent, state: ObjectState) -> Option<Self> {
        if wanted.first() != recorded.first()
            || wanted.pages() != recorded.pages()
            || matches!(state, ObjectState::Writable)
        {
            return None;
        }
        Some(Self(state))
    }

    #[verus_spec(r => ensures r == self.spec_state(), r != ObjectState::Writable)]
    pub fn state(self) -> ObjectState {
        proof! {
            use_type_invariant(&self);
        }
        self.0
    }

    #[verus_spec(r =>
        ensures
            r.is_some() == (self.spec_state() == source && source == saved
                && source != ObjectState::Writable && source_bytes == saved_bytes
                && source_bytes > 0 && source_bytes % (CHUNK as u64) == 0),
            r matches Some(check) ==> check.limit() == source_bytes && check.position() == 0
                && forall|a: Seq<u8>, b: Seq<u8>| a.len() == source_bytes && b.len() == saved_bytes
                    ==> #[trigger] check.matched(a, b),
    )]
    pub fn compare(
        self,
        source: ObjectState,
        saved: ObjectState,
        source_bytes: u64,
        saved_bytes: u64,
    ) -> Option<Comparison> {
        use ObjectState::{SealedExec, SealedRead};

        if !matches!(
            (self.0, source, saved),
            (SealedRead, SealedRead, SealedRead) | (SealedExec, SealedExec, SealedExec)
        ) || source_bytes != saved_bytes
            || source_bytes == 0
            || !source_bytes.is_multiple_of(CHUNK as u64)
        {
            return None;
        }
        let check = Comparison {
            consumed: 0,
            chunks: source_bytes / CHUNK as u64,
        };
        proof! {
            assert forall|a: Seq<u8>, b: Seq<u8>| a.len() == source_bytes && b.len() == saved_bytes
                implies #[trigger] check.matched(a, b) by {
                assert(a.take(0) =~= b.take(0));
            }
        }
        Some(check)
    }
}

#[verus_verify]
impl Comparison {
    #[verus_spec(r =>
        ensures
            r.is_none() == (self.position() == self.limit()),
            r.is_none() ==> forall|a: Seq<u8>, b: Seq<u8>| #[trigger] self.matched(a, b) ==> a == b,
            r matches Some(at) ==> at == self.position() && at + CHUNK <= self.limit(),
    )]
    pub fn offset(&self) -> Option<u64> {
        proof! {
            use_type_invariant(self);
        }
        if self.consumed == self.chunks {
            proof! {
                assert forall|a: Seq<u8>, b: Seq<u8>| #[trigger] self.matched(a, b)
                    implies a == b by {
                    assert(a.take(self.position()) =~= a);
                    assert(b.take(self.position()) =~= b);
                }
            }
            None
        } else {
            Some(self.consumed * CHUNK as u64)
        }
    }
}

verus! {

impl Comparison {
    pub fn step(
        self,
        at: u64,
        source: &[u8; CHUNK],
        saved: &[u8; CHUNK],
    ) -> (r: Option<Self>)
        ensures
            r.is_some() == (at == self.position() && at + CHUNK <= self.limit()
                && source@ == saved@),
            r matches Some(next) ==> next.limit() == self.limit()
                && next.position() == at + CHUNK
                && forall|a: Seq<u8>, b: Seq<u8>| #[trigger] self.matched(a, b)
                    && source@ == a.subrange(at as int, at + CHUNK)
                    && saved@ == b.subrange(at as int, at + CHUNK) ==> next.matched(a, b),
    {
        proof {
            use_type_invariant(&self);
        }
        if self.consumed == self.chunks || at != self.consumed * CHUNK as u64 {
            return None;
        }
        let mut i = 0;
        while i < CHUNK
            invariant
                i <= CHUNK,
                forall|j: int| 0 <= j < i ==> #[trigger] source@[j] == saved@[j],
            decreases CHUNK - i,
        {
            if source[i] != saved[i] {
                return None;
            }
            i += 1;
        }
        assert(source@ =~= saved@);
        let next = Self {
            consumed: self.consumed + 1,
            chunks: self.chunks,
        };
        proof {
            crate::proof::lemma_extend_match(self, next);
        }
        Some(next)
    }
}

} // verus!

#[verus_verify]
#[derive(Debug)]
pub struct PageDiff {
    pub(crate) chunks: usize,
    pub(crate) count: usize,
    pub(crate) first: usize,
}

#[verus_verify]
impl PageDiff {
    #[verus_spec(r =>
        ensures
            r.position() == 0,
            forall|a: Seq<u8>, b: Seq<u8>| a.len() == PAGE && b.len() == PAGE
                ==> #[trigger] r.measured(a, b),
    )]
    pub const fn new() -> Self {
        Self {
            chunks: 0,
            count: 0,
            first: PAGE,
        }
    }

    #[verus_spec(r =>
        ensures
            r.is_none() == (self.position() == PAGE),
            r matches Some(at) ==> at == self.position() && at + CHUNK <= PAGE,
    )]
    pub const fn offset(&self) -> Option<usize> {
        proof! {
            use_type_invariant(self);
        }
        if self.chunks == PAGE / CHUNK {
            None
        } else {
            Some(self.chunks * CHUNK)
        }
    }

    #[verus_spec(r =>
        ensures
            r.is_some() == (self.position() == PAGE),
            r matches Some((count, first)) ==> count <= PAGE && first <= PAGE
                && (count == 0 <==> first == PAGE)
                && forall|a: Seq<u8>, b: Seq<u8>| #[trigger] self.measured(a, b)
                    ==> crate::proof::difference_prefix(a, b, PAGE as int, count, first)
                        && (count == 0 <==> a == b),
    )]
    pub fn finish(self) -> Option<(usize, usize)> {
        proof! {
            use_type_invariant(&self);
        }
        if self.offset().is_some() {
            return None;
        }
        proof! {
            assert forall|a: Seq<u8>, b: Seq<u8>| #[trigger] self.measured(a, b)
                implies (self.count == 0 <==> a == b) by {
                if self.count == 0 {
                    assert(a =~= b);
                }
            }
        }
        Some((self.count, self.first))
    }
}

verus! {

impl Default for PageDiff {
    fn default() -> (r: Self)
        ensures
            r.position() == 0,
            forall|a: Seq<u8>, b: Seq<u8>| a.len() == PAGE && b.len() == PAGE
                ==> #[trigger] r.measured(a, b),
    {
        Self::new()
    }
}

impl PageDiff {
    pub fn step(
        self,
        at: usize,
        a: &[u8; CHUNK],
        b: &[u8; CHUNK],
    ) -> (r: Option<Self>)
        ensures
            r.is_some() == (at == self.position() && at + CHUNK <= PAGE),
            r matches Some(next) ==> next.position() == at + CHUNK
                && forall|x: Seq<u8>, y: Seq<u8>| #[trigger] self.measured(x, y)
                    && a@ == x.subrange(at as int, at + CHUNK)
                    && b@ == y.subrange(at as int, at + CHUNK) ==> next.measured(x, y),
    {
        proof {
            use_type_invariant(&self);
        }
        if self.offset()? != at {
            return None;
        }
        let mut i = 0;
        let mut count = self.count;
        let mut first = self.first;
        while i < CHUNK
            invariant
                i <= CHUNK,
                at == self.position(),
                at + CHUNK <= PAGE,
                count <= at + i,
                if count == 0 { first == PAGE } else { first < at + i },
                forall|x: Seq<u8>, y: Seq<u8>| #[trigger] self.measured(x, y)
                    && a@ == x.subrange(at as int, at + CHUNK)
                    && b@ == y.subrange(at as int, at + CHUNK)
                    ==> crate::proof::difference_prefix(x, y, at + i, count, first),
            decreases CHUNK - i,
        {
            let different = a[i] != b[i];
            let next_count = if different { count + 1 } else { count };
            let next_first = if different && count == 0 { at + i } else { first };
            assert forall|x: Seq<u8>, y: Seq<u8>| #[trigger] self.measured(x, y)
                && a@ == x.subrange(at as int, at + CHUNK)
                && b@ == y.subrange(at as int, at + CHUNK) implies
                crate::proof::difference_prefix(x, y, at + i + 1, next_count, next_first) by {
                assert(a@[i as int] == x[at + i]);
                assert(b@[i as int] == y[at + i]);
                crate::proof::lemma_difference_byte(
                    x, y, at + i, count, first, next_count, next_first,
                );
            }
            count = next_count;
            first = next_first;
            i += 1;
        }
        Some(Self {
            chunks: self.chunks + 1,
            count,
            first,
        })
    }
}

} // verus!

#[verus_verify]
pub const WORKING_WORDS: usize = 256;

#[verus_spec(r =>
    ensures
        match r {
            Some((block, word)) => word < WORKING_WORDS
                && page == block * 16384 + word * 64 + page % 64,
            None => page >= (u32::MAX + 1) * 16384,
        },
)]
pub fn working_word(page: u64) -> Option<(u32, usize)> {
    let word = page / 64;
    let block = word / WORKING_WORDS as u64;
    proof! {
        vstd::arithmetic::div_mod::lemma_fundamental_div_mod(page as int, 64);
        vstd::arithmetic::div_mod::lemma_fundamental_div_mod(word as int, 256);
    }
    if block > u64::from(u32::MAX) {
        return None;
    }
    Some((block as u32, (word % WORKING_WORDS as u64) as usize))
}

#[verus_spec(r =>
    ensures
        forall|bit: u64| bit < 64 ==> #[trigger] crate::proof::hot(r, bit)
            == (bit == page % 64 || crate::proof::hot(word, bit)),
)]
pub fn mark(word: u64, page: u64) -> u64 {
    let offset = page % 64;
    proof! {
        crate::proof::lemma_mark_page(word, offset);
    }
    word | (1u64 << offset)
}

#[verus_spec(r =>
    ensures
        r == crate::proof::hot(word, (page % 64) as u64),
)]
pub fn accessed(word: u64, page: u64) -> bool {
    word & (1u64 << (page % 64)) != 0
}

#[verus_spec(r =>
    ensures
        r == (pages >= 64 || word >> pages == 0),
        r ==> forall|bit: u64| bit < 64 && #[trigger] crate::proof::hot(word, bit) ==> bit < pages,
)]
pub fn valid_word(word: u64, pages: u64) -> bool {
    if pages >= 64 {
        return true;
    }
    proof! {
        crate::proof::lemma_working_tail(word, pages);
    }
    word >> pages == 0
}
