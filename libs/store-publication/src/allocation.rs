#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

use crate::Head;

#[verus_verify]
#[derive(Debug)]
pub struct Allocation {
    pub(crate) floor: u64,
    pub(crate) tail: u64,
    pub(crate) limit: u64,
}

#[verus_verify]
impl Head {
    #[verus_spec(r => ensures
        r.is_some() == (!crate::proof::retiring(self) && crate::proof::header(self).tail <= limit),
        r matches Some(a) ==> crate::proof::begins_allocation(self, a, limit),
    )]
    pub fn allocate(self, limit: u64) -> Option<Allocation> {
        proof! { use_type_invariant(&self); }
        let tail = self.header.tail;
        if self.retire || tail > limit {
            return None;
        }
        Some(Allocation {
            floor: tail,
            tail,
            limit,
        })
    }
}

#[verus_verify]
impl Allocation {
    #[verus_spec(r => ensures r == crate::proof::tail(*self))]
    pub const fn tail(&self) -> u64 {
        self.tail
    }

    #[verus_spec(r => ensures
        r.is_some() == crate::proof::fits(*old(self), blocks),
        r matches Some(start) ==> crate::proof::reserved(*old(self), *final(self), start, blocks),
        r.is_none() ==> *final(self) == *old(self),
    )]
    pub fn take(&mut self, blocks: u64) -> Option<u64> {
        proof! { use_type_invariant(&*self); }
        let start = self.tail;
        let end = start.checked_add(blocks)?;
        if end > self.limit {
            return None;
        }
        self.tail = end;
        Some(start)
    }

    #[verus_spec(r => ensures
        r.is_some() == (crate::proof::private_block(*old(self), block)
            || crate::proof::fits(*old(self), 1)),
        r matches Some(at) ==> crate::proof::replacement(*old(self), *final(self), block, at),
        r.is_none() ==> *final(self) == *old(self),
    )]
    pub fn replace(&mut self, block: u64) -> Option<u64> {
        if self.floor <= block && block < self.tail {
            Some(block)
        } else {
            self.take(1)
        }
    }
}
