#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod proof;

#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

#[verus_verify]
#[derive(Debug)]
pub struct Lookup<Slot> {
    digest: [u8; 32],
    reservation: Slot,
}

#[verus_verify]
#[derive(Debug)]
pub enum Resolution<Slot, Error> {
    Install { reservation: Slot, digest: [u8; 32] },
    Release { reservation: Slot, error: Error },
}

#[verus_verify]
impl<Slot> Lookup<Slot> {
    #[verus_spec(r => ensures
        proof::lookup_digest(r) == digest,
        proof::slot(r) == reservation,
    )]
    pub fn new(digest: [u8; 32], reservation: Slot) -> Self {
        Self {
            digest,
            reservation,
        }
    }

    #[verus_spec(r => ensures r == proof::lookup_digest(*self))]
    pub const fn digest(&self) -> [u8; 32] {
        self.digest
    }

    #[must_use]
    #[verus_spec(r => ensures proof::resolution(self, result, r))]
    pub fn resolve<E>(self, result: Result<u64, E>) -> Resolution<Slot, E> {
        match result {
            Ok(_) => Resolution::Install {
                reservation: self.reservation,
                digest: self.digest,
            },
            Err(error) => Resolution::Release {
                reservation: self.reservation,
                error,
            },
        }
    }
}

#[verus_verify]
#[derive(Debug)]
pub struct Read<const LIMIT: usize> {
    digest: [u8; 32],
    offset: u64,
    at: usize,
    wanted: usize,
}

#[verus_verify]
impl<const LIMIT: usize> Read<LIMIT> {
    #[verus_spec(r => ensures proof::admitted(r, digest, offset, buffer))]
    pub const fn new(digest: [u8; 32], offset: u64, buffer: (usize, usize)) -> Self {
        let (at, bytes) = buffer;
        let wanted = if bytes < LIMIT { bytes } else { LIMIT };
        Self {
            digest,
            offset,
            at,
            wanted,
        }
    }

    #[verus_spec(r => ensures
        (r.0, r.1) == proof::source(*self),
        r.2@ == old(scratch)@[..proof::wanted(*self)],
        final(scratch)@ == final(r.2)@ + old(scratch)@[proof::wanted(*self)..],
    )]
    pub fn source<'a>(&self, scratch: &'a mut [u8; LIMIT]) -> ([u8; 32], u64, &'a mut [u8]) {
        proof! { use_type_invariant(self); }
        let (into, _) = scratch.split_at_mut(self.wanted);
        (self.digest, self.offset, into)
    }

    #[verus_spec(r => ensures
        r.is_some() == proof::fits(self, count),
        r matches Some((at, data)) ==> at == proof::destination(self)
            && data@ == scratch@[..count as int],
    )]
    pub fn complete(self, scratch: &[u8; LIMIT], count: usize) -> Option<(usize, &[u8])> {
        proof! { use_type_invariant(&self); }
        if count > self.wanted || self.at.checked_add(count).is_none() {
            return None;
        }
        Some((self.at, scratch.split_at(count).0))
    }
}
