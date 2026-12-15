#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

use crate::ObjectState;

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
    Share,
    CopyOnWrite,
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
                if colours_match && !matches!(state, ObjectState::Writable) {
                    Some(Restore::Share)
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
