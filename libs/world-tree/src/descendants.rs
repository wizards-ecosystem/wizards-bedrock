#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

use crate::WorldState;

// An arena index stays unique until it has left every open ancestor.
#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Descendants<const N: usize> {
    pub(crate) words: [u64; N],
}

#[verus_verify]
impl<const N: usize> Descendants<N> {
    #[verus_spec(r =>
        ensures
            forall|slot: int| !#[trigger] r.member(slot),
    )]
    pub const fn empty() -> Self {
        let empty = Self { words: [0; N] };
        proof! {
            assert forall|slot: int| !#[trigger] empty.member(slot) by {
                if 0 <= slot < 64 * N {
                    assert(empty.words@[slot / 64] == 0);
                    let bit = u64::from(slot % 64);
                    assert(0u64 & (1u64 << bit) == 0) by (bit_vector);
                }
            }
        }
        empty
    }

    #[verus_spec(r =>
        ensures
            r == self.spec_word(at),
    )]
    pub fn word(&self, at: usize) -> u64 {
        if at < N { self.words[at] } else { 0 }
    }

    #[verus_spec(r =>
        ensures
            r == self.member(slot as int),
    )]
    pub fn contains(&self, slot: u32) -> bool {
        let at = slot as usize / 64;
        at < N && self.words[at] & (1u64 << u64::from(slot % 64)) != 0
    }

    #[verus_spec(r =>
        ensures
            crate::proof::nothing_joins_once_dying(owner, r),
            r.is_ok() == (owner == WorldState::Live && slot / 64 < N
                && !old(self).member(slot as int)),
            r.is_ok() ==> forall|i: int| #[trigger] final(self).member(i)
                == (old(self).member(i) || i == slot),
            r.is_err() ==> *final(self) == *old(self),
    )]
    pub fn insert(&mut self, owner: WorldState, slot: u32) -> Result<(), DescendantRefusal> {
        if !matches!(owner, WorldState::Live) {
            return Err(DescendantRefusal::Frozen);
        }
        let at = slot as usize / 64;
        if at >= N {
            return Err(DescendantRefusal::Full);
        }
        if self.contains(slot) {
            return Err(DescendantRefusal::Present);
        }
        self.change(slot, true);
        Ok(())
    }

    #[verus_spec(r =>
        ensures
            r.is_ok() == old(self).member(slot as int),
            r.is_ok() ==> forall|i: int| #[trigger] final(self).member(i)
                == (old(self).member(i) && i != slot),
            r.is_err() ==> *final(self) == *old(self),
    )]
    pub fn remove(&mut self, slot: u32) -> Result<(), DescendantRefusal> {
        if !self.contains(slot) {
            return Err(DescendantRefusal::Absent);
        }
        self.change(slot, false);
        Ok(())
    }

    #[verus_spec(
        requires
            slot / 64 < N,
        ensures
            forall|i: int| #[trigger] final(self).member(i)
                == (if i == slot { present } else { old(self).member(i) }),
    )]
    fn change(&mut self, slot: u32, present: bool) {
        let at = slot as usize / 64;
        let bit = u64::from(slot % 64);
        let word = self.words[at];
        let mask = 1u64 << bit;
        self.words[at] = if present { word | mask } else { word & !mask };
        proof! {
            assert forall|i: int| #[trigger] self.member(i)
                == (if i == slot { present } else { old(self).member(i) }) by {
                if i / 64 == at {
                    let b = (i % 64) as u64;
                    crate::proof::lemma_change(word, bit, b, present);
                    assert((i == slot) == (b == bit));
                }
            }
        }
    }
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DescendantRefusal {
    Frozen,
    Present,
    Full,
    Absent,
}
