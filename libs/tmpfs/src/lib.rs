#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod arena;
mod handles;
pub mod proof;

#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

use arena::Arena;
pub use handles::{Handles, Open};

#[verus_verify]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidName,
    Exists,
    NotFound,
    Stale,
    NoSpace,
}

#[verus_verify]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorldId {
    slot: usize,
    generation: u64,
}

#[verus_verify]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    world: WorldId,
    slot: usize,
    generation: u64,
}

#[verus_verify]
#[derive(Clone, Copy, Debug)]
struct File<const N: usize> {
    name: [u8; N],
    name_len: usize,
    generation: u64,
    live: bool,
}

#[verus_verify]
impl<const N: usize> File<N> {
    #[verus_spec(r => ensures !r.live, r.generation == generation)]
    const fn empty(generation: u64) -> Self {
        Self {
            name: [0; N],
            name_len: 0,
            generation,
            live: false,
        }
    }
}

#[verus_verify]
#[derive(Clone, Copy, Debug)]
struct World<const F: usize, const N: usize, const B: usize> {
    files: [File<N>; F],
    arena: Arena<F, B>,
    generation: u64,
    live: bool,
}

#[verus_verify]
impl<const F: usize, const N: usize, const B: usize> World<F, N, B> {
    #[verus_spec(r => ensures !r.live, r.generation == 0)]
    const fn empty() -> Self {
        Self {
            files: [File::empty(0); F],
            arena: Arena::new(0),
            generation: 0,
            live: false,
        }
    }

    #[verus_spec(r => ensures
        r.is_ok() == (file.world == id && proof::live(*self, file)),
        r matches Ok(i) ==> i == file.slot && i < F,
    )]
    fn index(&self, id: WorldId, file: FileId) -> Result<usize, Error> {
        if file.world.slot != id.slot || file.world.generation != id.generation || file.slot >= F {
            return Err(Error::Stale);
        }
        let entry = &self.files[file.slot];
        if entry.live && entry.generation == file.generation {
            Ok(file.slot)
        } else {
            Err(Error::Stale)
        }
    }
}

#[verus_verify]
#[derive(Debug)]
pub struct Tmpfs<const W: usize, const F: usize, const N: usize, const B: usize> {
    worlds: [World<F, N, B>; W],
}

#[verus_verify]
impl<const W: usize, const F: usize, const N: usize, const B: usize> Tmpfs<W, F, N, B> {
    #[verus_spec(r => ensures proof::empty(r))]
    pub const fn new() -> Self {
        Self {
            worlds: [World::empty(); W],
        }
    }

    #[verus_spec(r => ensures
        r.is_err() ==> *final(self) == *old(self),
        r matches Ok(id) ==> proof::current(*final(self), id),
        byte_limit > B ==> r.is_err(),
    )]
    pub fn create_world(&mut self, byte_limit: usize) -> Result<WorldId, Error> {
        if byte_limit > B {
            return Err(Error::NoSpace);
        }
        let slot = self.vacant_world().ok_or(Error::NoSpace)?;
        let world = &mut self.worlds[slot];
        world.generation += 1;
        world.live = true;
        world.arena = Arena::new(byte_limit);
        Ok(WorldId {
            slot,
            generation: world.generation,
        })
    }

    #[verus_spec(r => ensures
        r.is_err() ==> *final(self) == *old(self),
        r.is_ok() ==> !proof::current(*final(self), id),
    )]
    pub fn destroy_world(&mut self, id: WorldId) -> Result<(), Error> {
        let slot = self.world_index(id)?;
        let world = &mut self.worlds[slot];
        world.reset();
        Ok(())
    }

    pub fn usage(&self, id: WorldId) -> Result<(usize, usize), Error> {
        let slot = self.world_index(id)?;
        let arena = &self.worlds[slot].arena;
        Ok((arena.used, arena.limit))
    }

    #[verus_spec(r => ensures
        r.is_err() ==> *final(self) == *old(self),
        r matches Ok(file) ==> proof::created(*old(self), *final(self), id, file),
        !proof::valid_name(name@, N as int) ==> r == Err(Error::InvalidName),
        proof::full(*old(self), id) ==> r.is_err(),
    )]
    pub fn create(&mut self, id: WorldId, name: &[u8]) -> Result<FileId, Error> {
        if !valid_name(name, N) {
            return Err(Error::InvalidName);
        }
        let at = self.world_index(id)?;
        let world = &self.worlds[at];
        if world.find(name).is_some() {
            return Err(Error::Exists);
        }
        let slot = world.vacant().ok_or(Error::NoSpace)?;
        let file = &mut self.worlds[at].files[slot];
        file.generation += 1;
        file.name[..name.len()].copy_from_slice(name);
        file.name_len = name.len();
        file.live = true;
        Ok(FileId {
            world: id,
            slot,
            generation: file.generation,
        })
    }

    #[verus_spec(r => ensures
        r matches Ok(file) ==> proof::present(*self, id, file),
    )]
    pub fn lookup(&self, id: WorldId, name: &[u8]) -> Result<FileId, Error> {
        let world = &self.worlds[self.world_index(id)?];
        let slot = world.find(name).ok_or(Error::NotFound)?;
        Ok(FileId {
            world: id,
            slot,
            generation: world.files[slot].generation,
        })
    }

    #[verus_spec(r => ensures
        r.is_ok() == proof::present(*self, id, file),
        r matches Ok(count) ==> count <= old(out).len(),
        r.is_err() ==> final(out)@ == old(out)@,
    )]
    pub fn read(
        &self,
        id: WorldId,
        file: FileId,
        offset: usize,
        out: &mut [u8],
    ) -> Result<usize, Error> {
        let world = &self.worlds[self.world_index(id)?];
        let index = world.index(id, file)?;
        Ok(world.arena.read(index, offset, out))
    }

    #[verus_spec(r => ensures
        r.is_err() ==> *final(self) == *old(self),
        r.is_ok() == (proof::present(*old(self), id, file)
            && (bytes.len() == 0 || proof::room(*old(self), id, file, offset + bytes.len()))),
        r matches Ok(count) ==> count == bytes.len() && proof::present(*old(self), id, file),
    )]
    pub fn write(
        &mut self,
        id: WorldId,
        file: FileId,
        offset: usize,
        bytes: &[u8],
    ) -> Result<usize, Error> {
        let slot = self.world_index(id)?;
        let index = self.worlds[slot].index(id, file)?;
        let result = self.worlds[slot].arena.write(index, offset, bytes);
        proof! {
            if result.is_err() {
                assert(self.worlds =~= old(self).worlds);
            }
        }
        result
    }

    #[verus_spec(r => ensures
        r.is_err() ==> *final(self) == *old(self),
        r.is_ok() == proof::room(*old(self), id, file, len as int),
    )]
    pub fn truncate(&mut self, id: WorldId, file: FileId, len: usize) -> Result<(), Error> {
        self.resize(id, file, len)?;
        Ok(())
    }

    #[verus_spec(r => ensures
        r.is_err() ==> *final(self) == *old(self),
        r.is_ok() == proof::room(*old(self), id, file, len as int),
        r matches Ok((slot, index)) ==> proof::present(*old(self), id, file)
            && slot == id.slot && index == file.slot && slot < W && index < F,
    )]
    fn resize(&mut self, id: WorldId, file: FileId, len: usize) -> Result<(usize, usize), Error> {
        let slot = self.world_index(id)?;
        let index = self.worlds[slot].index(id, file)?;
        let result = self.worlds[slot].arena.resize(index, len);
        proof! {
            if result.is_err() {
                assert(self.worlds =~= old(self).worlds);
            }
        }
        result?;
        Ok((slot, index))
    }

    #[verus_spec(r => ensures
        r.is_err() ==> *final(self) == *old(self),
        r.is_ok() ==> proof::present(*old(self), id, file)
            && !proof::present(*final(self), id, file),
    )]
    pub fn unlink(&mut self, id: WorldId, file: FileId) -> Result<(), Error> {
        let (slot, index) = self.resize(id, file, 0)?;
        self.worlds[slot].files[index] = File::empty(file.generation);
        Ok(())
    }

    #[verus_spec(r => ensures
        r.is_ok() == proof::current(*self, id),
        r matches Ok(i) ==> i == id.slot && i < W,
    )]
    fn world_index(&self, id: WorldId) -> Result<usize, Error> {
        if id.slot >= W {
            return Err(Error::Stale);
        }
        let world = &self.worlds[id.slot];
        if world.live && world.generation == id.generation {
            Ok(id.slot)
        } else {
            Err(Error::Stale)
        }
    }
}

#[verus_verify]
impl<const W: usize, const F: usize, const N: usize, const B: usize> Default for Tmpfs<W, F, N, B> {
    fn default() -> Self {
        Self::new()
    }
}

verus! {

impl<const W: usize, const F: usize, const N: usize, const B: usize> Tmpfs<W, F, N, B> {
    fn vacant_world(&self) -> (r: Option<usize>)
        ensures
            r matches Some(i) ==> i < W && !self.worlds@[i as int].live
                && self.worlds@[i as int].generation < u64::MAX,
    {
        let mut i = 0;
        while i < W
            invariant i <= W,
            decreases W - i,
        {
            let world = &self.worlds[i];
            if !world.live && world.generation < u64::MAX {
                return Some(i);
            }
            i += 1;
        }
        None
    }
}

impl<const F: usize, const N: usize, const B: usize> World<F, N, B> {
    fn reset(&mut self)
        ensures
            !final(self).live,
            final(self).generation == old(self).generation,
    {
        self.arena = Arena::new(0);
        let mut i = 0;
        while i < F
            invariant
                i <= F,
                self.generation == old(self).generation,
            decreases F - i,
        {
            let generation = self.files[i].generation;
            self.files[i] = File::empty(generation);
            i += 1;
        }
        self.live = false;
    }

    fn vacant(&self) -> (r: Option<usize>)
        ensures
            r matches Some(i) ==> i < F && !self.files@[i as int].live
                && self.files@[i as int].generation < u64::MAX,
    {
        let mut i = 0;
        while i < F
            invariant i <= F,
            decreases F - i,
        {
            let file = &self.files[i];
            if !file.live && file.generation < u64::MAX {
                return Some(i);
            }
            i += 1;
        }
        None
    }

    fn find(&self, name: &[u8]) -> (r: Option<usize>)
        ensures
            r matches Some(i) ==> i < F && self.files@[i as int].live,
    {
        let mut i = 0;
        while i < F
            invariant i <= F,
            decreases F - i,
        {
            let file = &self.files[i];
            if file.live && name.len() == file.name_len && name.len() <= N
                && &file.name[..name.len()] == name
            {
                return Some(i);
            }
            i += 1;
        }
        None
    }
}

fn valid_name(name: &[u8], limit: usize) -> (r: bool)
    ensures
        r == proof::valid_name(name@, limit as int),
{
    if name.is_empty() || name.len() > limit
        || (name.len() == 1 && name[0] == b'.')
        || (name.len() == 2 && name[0] == b'.' && name[1] == b'.')
    {
        return false;
    }
    let mut i = 0;
    while i < name.len()
        invariant
            i <= name.len(),
            forall|j: int| 0 <= j < i ==> #[trigger] name@[j] != 0 && name@[j] != b'/',
        decreases name.len() - i,
    {
        if name[i] == 0 || name[i] == b'/' {
            return false;
        }
        i += 1;
    }
    true
}

}

#[cfg(test)]
mod tests {
    use super::{Error, Tmpfs};

    #[test]
    fn files_share_a_bounded_world_without_leaking_reused_bytes() {
        let mut fs = Tmpfs::<2, 4, 16, 16>::new();
        let first = fs.create_world(16).unwrap();
        let other = fs.create_world(16).unwrap();
        let a = fs.create(first, b"a").unwrap();
        let b = fs.create(first, b"b").unwrap();
        let c = fs.create(other, b"a").unwrap();
        fs.write(first, a, 0, b"1234").unwrap();
        fs.write(first, b, 0, b"other").unwrap();
        fs.write(other, c, 0, b"secret").unwrap();
        assert_eq!(fs.read(other, a, 0, &mut [0; 4]), Err(Error::Stale));
        fs.truncate(first, a, 11).unwrap();
        assert_eq!(fs.usage(first), Ok((16, 16)));
        assert_eq!(fs.write(first, b, 5, b"!"), Err(Error::NoSpace));
        let mut bytes = [0; 5];
        assert_eq!(fs.read(first, b, 0, &mut bytes), Ok(5));
        assert_eq!(&bytes, b"other");
        fs.truncate(first, a, 1).unwrap();
        fs.write(first, b, 5, b"!").unwrap();
        fs.unlink(first, a).unwrap();
        let replacement = fs.create(first, b"a").unwrap();
        assert_ne!(a, replacement);
        assert_eq!(fs.read(first, a, 0, &mut bytes), Err(Error::Stale));
        fs.truncate(first, replacement, 5).unwrap();
        assert_eq!(fs.read(first, replacement, 0, &mut bytes), Ok(5));
        assert_eq!(bytes, [0; 5]);
        let mut actual = [0; 6];
        assert_eq!(fs.read(first, b, 0, &mut actual), Ok(6));
        assert_eq!(&actual, b"other!");
        fs.destroy_world(first).unwrap();
        let reused = fs.create_world(16).unwrap();
        assert_ne!(first, reused);
        assert_eq!(fs.lookup(first, b"a"), Err(Error::Stale));
        assert_eq!(fs.usage(reused), Ok((0, 16)));
        assert_eq!(fs.read(other, c, 0, &mut actual), Ok(6));
        assert_eq!(&actual, b"secret");
    }
}
