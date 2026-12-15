#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

use crate::{Error, FileId, Tmpfs, WorldId};

#[verus_verify]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Open {
    Create,
    Lookup,
}

#[verus_verify]
#[derive(Debug)]
pub struct Handles<const H: usize> {
    pub(crate) entries: [Option<(u64, FileId)>; H],
    pub(crate) mask: u64,
    pub(crate) next: u64,
}

#[verus_verify]
impl<const H: usize> Handles<H> {
    #[verus_spec(r => ensures crate::proof::fresh(r, mask))]
    pub const fn new(mask: u64) -> Self {
        Self {
            entries: [None; H],
            mask,
            next: 1,
        }
    }

    #[verus_spec(r => ensures
        r.is_err() ==> *final(self) == *old(self) && *final(store) == *old(store),
        crate::proof::exhausted(*old(self)) ==> r.is_err(),
        r matches Ok(token) ==> crate::proof::opened(*old(self), *final(self), token),
    )]
    pub fn open<const W: usize, const F: usize, const N: usize, const B: usize>(
        &mut self,
        store: &mut Tmpfs<W, F, N, B>,
        id: WorldId,
        mode: Open,
        name: &[u8],
    ) -> Result<u64, Error> {
        let slot = self.vacant().ok_or(Error::NoSpace)?;
        let mut ordinal = self.next;
        if ordinal == self.mask {
            ordinal = ordinal.checked_add(1).ok_or(Error::NoSpace)?;
        }
        let next = ordinal.checked_add(1).ok_or(Error::NoSpace)?;
        let token = ordinal ^ self.mask;
        let file = match mode {
            Open::Create => store.create(id, name)?,
            Open::Lookup => store.lookup(id, name)?,
        };
        proof! {
            use_type_invariant(&*self);
            crate::proof::lemma_token(ordinal, self.mask);
        }
        self.next = next;
        self.entries[slot] = Some((token, file));
        proof! {
            assert(crate::proof::installed(*old(self), *self, slot as int, token, file));
        }
        Ok(token)
    }

    #[verus_spec(r => ensures
        r matches Ok(file) ==> crate::proof::names(*self, token, file),
        r.is_err() ==> !crate::proof::issued(*self, token),
    )]
    pub fn file(&self, token: u64) -> Result<FileId, Error> {
        let (_, file) = self.find(token)?;
        Ok(file)
    }

    #[verus_spec(r => ensures
        r.is_err() ==> *final(self) == *old(self),
        r.is_ok() ==> crate::proof::closed(*old(self), *final(self), token),
    )]
    pub fn close(&mut self, token: u64) -> Result<(), Error> {
        let (slot, _file) = self.find(token)?;
        proof! { use_type_invariant(&*self); }
        self.entries[slot] = None;
        proof! {
            assert(crate::proof::removed(*old(self), *self, slot as int, token, _file));
        }
        Ok(())
    }

    #[verus_spec(r => ensures
        r.is_err() ==> *final(self) == *old(self) && *final(store) == *old(store),
        r.is_ok() ==> crate::proof::unlinked(*old(self), *final(self), token, *final(store), id),
    )]
    pub fn unlink<const W: usize, const F: usize, const N: usize, const B: usize>(
        &mut self,
        store: &mut Tmpfs<W, F, N, B>,
        id: WorldId,
        token: u64,
    ) -> Result<(), Error> {
        let file = self.file(token)?;
        store.unlink(id, file)?;
        proof! { use_type_invariant(&*self); }
        self.purge(file);
        proof! { crate::proof::lemma_invalidated(*old(self), *self, file); }
        Ok(())
    }
}

#[verus_verify]
impl FileId {
    #[verus_spec(r => ensures r == (self == other))]
    fn same(self, other: Self) -> bool {
        self.world.slot == other.world.slot
            && self.world.generation == other.world.generation
            && self.slot == other.slot
            && self.generation == other.generation
    }
}

verus! {

impl<const H: usize> Handles<H> {
    fn vacant(&self) -> (r: Option<usize>)
        ensures
            r matches Some(i) ==> i < H && self.entries@[i as int].is_none(),
    {
        let mut i = 0;
        while i < H
            invariant i <= H,
            decreases H - i,
        {
            if self.entries[i].is_none() {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    fn find(&self, token: u64) -> (r: Result<(usize, FileId), Error>)
        ensures
            r matches Ok((i, file)) ==> i < H && self.entries@[i as int] == Some((token, file)),
            r.is_err() ==> !crate::proof::issued(*self, token),
    {
        let mut i = 0;
        while i < H
            invariant
                i <= H,
                forall|j: int| 0 <= j < i
                    ==> !crate::proof::matches_token(#[trigger] self.entries@[j], token),
            decreases H - i,
        {
            let entry = self.entries[i];
            match entry {
                Some((handle, file)) if handle == token => return Ok((i, file)),
                _ => {}
            }
            i += 1;
        }
        Err(Error::Stale)
    }

    #[verifier::loop_isolation(false)]
    fn purge(&mut self, file: FileId)
        ensures
            crate::proof::purged(*old(self), *final(self), file),
    {
        let mut i = 0;
        while i < H
            invariant
                i <= H,
                self.mask == old(self).mask,
                self.next == old(self).next,
                forall|j: int| 0 <= j < H ==> #[trigger] self.entries@[j] ==
                    if j < i {
                        crate::proof::without(old(self).entries@[j], file)
                    } else {
                        old(self).entries@[j]
                    },
            decreases H - i,
        {
            let belongs = match self.entries[i] {
                Some((_, candidate)) => candidate.same(file),
                None => false,
            };
            if belongs {
                proof { use_type_invariant(&*self); }
                self.entries[i] = None;
            }
            i += 1;
        }
    }
}

}
