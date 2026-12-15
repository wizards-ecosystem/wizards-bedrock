#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_spec, verus_verify};

#[verus_verify]
pub const PAGE: usize = 4096;
#[verus_verify]
pub const WAYS: usize = 4;
#[verus_verify]
const SETS: usize = 112;
#[verus_verify]
const LITERAL: u32 = 0x8000_0000;

#[verus_verify]
#[derive(Debug)]
pub struct Dictionary {
    pub(crate) slots: [u64; SETS * WAYS],
}

#[verus_verify]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Zero,
    Literal,
    Previous(u64),
}

#[verus_spec(r => ensures r == (0x8000_0001 <= tag <= 0x8000_01c0))]
pub fn is_literal(tag: u32) -> bool {
    tag > LITERAL && tag <= LITERAL + 448
}

#[verus_spec(r => ensures r == (crate::proof::page_bytes(data).len() == PAGE))]
fn full(data: &[&[u8]; 3]) -> bool {
    let a = data[0].len();
    let b = data[1].len();
    a <= PAGE && b <= PAGE - a && data[2].len() == PAGE - a - b
}

#[verus_spec(r =>
    ensures
        r == if index < crate::proof::page_bytes(data).len() {
            crate::proof::page_bytes(data)[index as int]
        } else {
            0
        },
)]
fn byte(data: &[&[u8]; 3], index: usize) -> u8 {
    if index < data[0].len() {
        return data[0][index];
    }
    let second = index - data[0].len();
    if second < data[1].len() {
        return data[1][second];
    }
    let third = second - data[1].len();
    if third < data[2].len() {
        data[2][third]
    } else {
        0
    }
}

#[verus_spec(r => ensures r <= 444, r == (hash % 112) * 4)]
fn base(hash: u64) -> usize {
    (hash % SETS as u64) as usize * WAYS
}

verus! {

impl Dictionary {
    pub exec const EMPTY: Self
        ensures
            forall|slot: int| 0 <= slot < 448 ==> #[trigger] Self::EMPTY.view()[slot] == 0,
    {
        Self { slots: [0; SETS * WAYS] }
    }

    pub fn zero(&self, data: &[&[u8]; 3], at: u64, limit: u64) -> (r: Option<u32>)
        ensures
            r.is_some() == (4 <= at <= limit && crate::proof::zero_page(data)),
            r matches Some(tag) ==> crate::proof::page_step(self.view(), tag, at, limit)
                == Some((Source::Zero, self.view())),
    {
        if at < 4 || at > limit || !full(data) {
            return None;
        }
        let mut i = 0;
        while i < PAGE
            invariant
                i <= PAGE,
                crate::proof::page_bytes(data).len() == PAGE,
                forall|j: int| 0 <= j < i ==> #[trigger] crate::proof::page_bytes(data)[j] == 0,
            decreases PAGE - i,
        {
            if byte(data, i) != 0 {
                return None;
            }
            i += 1;
        }
        Some(0)
    }

    pub fn duplicate(
        &self,
        candidate: (usize, u64),
        at: u64,
        limit: u64,
        data: &[&[u8]; 3],
        saved: &[&[u8]; 3],
    ) -> (r: Option<u32>)
        ensures
            r.is_some() == (
                4 <= at <= limit && candidate.0 < 448
                && self.view()[candidate.0 as int] == candidate.1
                && 4 <= candidate.1 && candidate.1 + PAGE <= at - 4
                && crate::proof::page_bytes(data).len() == PAGE
                && crate::proof::page_bytes(data) == crate::proof::page_bytes(saved)
            ),
            r matches Some(tag) ==> crate::proof::page_step(self.view(), tag, at, limit)
                == Some((Source::Previous(candidate.1), self.view())),
    {
        let (slot, previous) = candidate;
        if at < 4 || at > limit || slot >= self.slots.len() || self.slots[slot] != previous
            || previous < 4 || previous > at - 4 || (PAGE as u64) > at - 4 - previous
            || !full(data) || !full(saved)
        {
            return None;
        }
        let mut i = 0;
        while i < PAGE
            invariant
                i <= PAGE,
                crate::proof::page_bytes(data).len() == PAGE,
                crate::proof::page_bytes(saved).len() == PAGE,
                forall|j: int| 0 <= j < i ==> #[trigger] crate::proof::page_bytes(data)[j]
                    == crate::proof::page_bytes(saved)[j],
            decreases PAGE - i,
        {
            if byte(data, i) != byte(saved, i) {
                return None;
            }
            i += 1;
        }
        assert(crate::proof::page_bytes(data) =~= crate::proof::page_bytes(saved));
        Some(slot as u32 + 1)
    }

    pub fn insert(&mut self, hash: u64, at: u64, limit: u64) -> (r: Option<u32>)
        ensures
            r.is_some() == (4 <= at && at + PAGE <= limit),
            match r {
                Some(tag) => crate::proof::page_step(old(self).view(), tag, at, limit)
                    == Some((Source::Literal, final(self).view())),
                None => *final(self) == *old(self),
            },
    {
        if at < 4 || at > limit || (PAGE as u64) > limit - at {
            return None;
        }
        let start = base(hash);
        let mut slot = start + (hash / SETS as u64 % WAYS as u64) as usize;
        let mut i = start;
        while i < start + WAYS
            invariant
                start <= 444,
                start <= i <= start + WAYS,
                start <= slot < start + WAYS,
                *self == *old(self),
            decreases start + WAYS - i,
        {
            if self.slots[i] == 0 {
                slot = i;
                break;
            }
            i += 1;
        }
        self.slots[slot] = at;
        Some(LITERAL + slot as u32 + 1)
    }
}

} // verus!

#[verus_verify]
impl Dictionary {
    #[verus_spec(r =>
        ensures
            match r {
                Some((slot, offset)) => slot < 448 && slot == (hash % 112) * 4 + way
                    && offset != 0 && offset == self.view()[slot as int],
                None => way >= 4 || self.view()[((hash % 112) * 4 + way) as int] == 0,
            },
    )]
    pub fn candidate(&self, hash: u64, way: usize) -> Option<(usize, u64)> {
        if way >= WAYS {
            return None;
        }
        let slot = base(hash) + way;
        let previous = self.slots[slot];
        if previous == 0 {
            None
        } else {
            Some((slot, previous))
        }
    }

    #[verus_spec(r =>
        ensures
            crate::proof::page_step(old(self).view(), tag, at, limit) == match r {
                Some(source) => Some((source, final(self).view())),
                None => None,
            },
            r.is_none() ==> *final(self) == *old(self),
    )]
    pub fn decode(&mut self, tag: u32, at: u64, limit: u64) -> Option<Source> {
        if at < 4 || at > limit {
            return None;
        }
        if tag == 0 {
            return Some(Source::Zero);
        }
        if tag > LITERAL {
            let slot = (tag - LITERAL - 1) as usize;
            if slot >= self.slots.len() || PAGE as u64 > limit - at {
                return None;
            }
            self.slots[slot] = at;
            return Some(Source::Literal);
        }
        let slot = (tag - 1) as usize;
        if slot >= self.slots.len() {
            return None;
        }
        let previous = self.slots[slot];
        if previous < 4 || previous > at - 4 || PAGE as u64 > at - 4 - previous {
            return None;
        }
        Some(Source::Previous(previous))
    }
}
