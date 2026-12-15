#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

use crate::{BLOCK_BYTES, Corrupt};

#[verus_verify]
#[derive(Debug)]
pub struct Stream {
    pub(crate) len: u64,
    pub(crate) digest: [u8; 32],
    pub(crate) covered: u64,
}

#[verus_verify]
#[derive(Debug)]
pub struct Chunk {
    pub index: u64,
    pub offset: u64,
    pub bytes: usize,
}

#[verus_verify]
impl Chunk {
    #[verus_spec(r => ensures
        r.is_some() == (at < len),
        r matches Some(c) ==> {
            &&& c.offset == c.index * BLOCK_BYTES
            &&& c.offset == at - at % (BLOCK_BYTES as u64)
            &&& c.offset <= at < c.offset + c.bytes <= len
            &&& 0 < c.bytes <= BLOCK_BYTES
            &&& c.bytes < BLOCK_BYTES ==> c.offset + c.bytes == len
        },
    )]
    pub fn containing(len: u64, at: u64) -> Option<Self> {
        if at >= len {
            return None;
        }
        proof! {
            vstd::arithmetic::div_mod::lemma_fundamental_div_mod(at as int, BLOCK_BYTES as int);
        }
        let index = at / BLOCK_BYTES as u64;
        let offset = index * BLOCK_BYTES as u64;
        let bytes = (len - offset).min(BLOCK_BYTES as u64) as usize;
        Some(Self {
            index,
            offset,
            bytes,
        })
    }
}

#[verus_verify]
impl Stream {
    #[verus_spec(r => ensures r.length() == len, r.expected() == digest, r.prefix() == 0)]
    pub const fn new(len: u64, digest: [u8; 32]) -> Self {
        proof! { assert(0u64 % (BLOCK_BYTES as u64) == 0) by (compute); }
        Self {
            len,
            digest,
            covered: 0,
        }
    }

    #[verus_spec(r => ensures
        r.is_err() == (hashed != old(self).prefix()),
        r == Ok(None) <==> hashed == old(self).prefix() && hashed == old(self).length(),
        r matches Ok(Some(c)) ==> {
            &&& c.offset == old(self).prefix() && c.offset == hashed
            &&& c.offset == c.index * BLOCK_BYTES
            &&& 0 < c.bytes <= BLOCK_BYTES
            &&& final(self).prefix() == c.offset + c.bytes <= old(self).length()
            &&& c.bytes < BLOCK_BYTES ==> final(self).prefix() == old(self).length()
        },
        final(self).expected() == old(self).expected(),
        final(self).length() == old(self).length(),
        r.is_err() || r == Ok(None) ==> *final(self) == *old(self),
    )]
    pub fn next_chunk(&mut self, hashed: u64) -> Result<Option<Chunk>, Corrupt> {
        proof! { use_type_invariant(&*self); }
        if hashed != self.covered {
            return Err(Corrupt);
        }
        let Some(chunk) = Chunk::containing(self.len, hashed) else {
            return Ok(None);
        };
        proof! {
            vstd::arithmetic::div_mod::lemma_mod_add_multiples_vanish(hashed as int, BLOCK_BYTES as int);
        }
        self.covered += chunk.bytes as u64;
        Ok(Some(chunk))
    }

    #[verus_spec(r => ensures
        r == (self.prefix() == self.length() && hashed == self.length()
            && crate::proof::equal(digest@, self.expected()@)),
    )]
    pub fn complete(self, hashed: u64, digest: [u8; 32]) -> bool {
        self.covered == self.len && hashed == self.len && digest == self.digest
    }
}
