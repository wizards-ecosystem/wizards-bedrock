#![no_std]
#![forbid(unsafe_code)]

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    InvalidName,
    Exists,
    NotFound,
    Stale,
    NoSpace,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WorldId {
    slot: usize,
    generation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileId {
    world: WorldId,
    slot: usize,
    generation: u64,
}

#[derive(Clone, Copy, Debug)]
struct File<const NAME: usize> {
    name: [u8; NAME],
    name_len: usize,
    len: usize,
    generation: u64,
    live: bool,
}

impl<const NAME: usize> File<NAME> {
    const EMPTY: Self = Self {
        name: [0; NAME],
        name_len: 0,
        len: 0,
        generation: 0,
        live: false,
    };
}

#[derive(Clone, Copy, Debug)]
struct World<const FILES: usize, const NAME: usize, const BYTES: usize> {
    files: [File<NAME>; FILES],
    data: [u8; BYTES],
    generation: u64,
    live: bool,
    limit: usize,
    used: usize,
}

impl<const FILES: usize, const NAME: usize, const BYTES: usize> World<FILES, NAME, BYTES> {
    const EMPTY: Self = Self {
        files: [File::EMPTY; FILES],
        data: [0; BYTES],
        generation: 0,
        live: false,
        limit: 0,
        used: 0,
    };
}

#[derive(Debug)]
pub struct Tmpfs<const WORLDS: usize, const FILES: usize, const NAME: usize, const BYTES: usize> {
    worlds: [World<FILES, NAME, BYTES>; WORLDS],
}

impl<const WORLDS: usize, const FILES: usize, const NAME: usize, const BYTES: usize>
    Tmpfs<WORLDS, FILES, NAME, BYTES>
{
    pub const fn new() -> Self {
        Self {
            worlds: [World::EMPTY; WORLDS],
        }
    }

    pub fn create_world(&mut self, byte_limit: usize) -> Result<WorldId, Error> {
        if byte_limit > BYTES {
            return Err(Error::NoSpace);
        }
        let (slot, world) = self
            .worlds
            .iter_mut()
            .enumerate()
            .find(|(_, world)| !world.live && world.generation < u64::MAX)
            .ok_or(Error::NoSpace)?;
        world.generation += 1;
        world.live = true;
        world.limit = byte_limit;
        world.used = 0;
        Ok(WorldId {
            slot,
            generation: world.generation,
        })
    }

    pub fn destroy_world(&mut self, id: WorldId) -> Result<(), Error> {
        let world = self.world_mut(id)?;
        world.data.fill(0);
        for file in &mut world.files {
            file.name.fill(0);
            file.name_len = 0;
            file.len = 0;
            file.live = false;
        }
        world.live = false;
        world.used = 0;
        Ok(())
    }

    pub fn usage(&self, id: WorldId) -> Result<(usize, usize), Error> {
        let world = self.world(id)?;
        Ok((world.used, world.limit))
    }

    pub fn create(&mut self, id: WorldId, name: &[u8]) -> Result<FileId, Error> {
        if name.is_empty()
            || name.len() > NAME
            || name == b"."
            || name == b".."
            || name.iter().any(|&byte| byte == 0 || byte == b'/')
        {
            return Err(Error::InvalidName);
        }
        let world = self.world_mut(id)?;
        if world
            .files
            .iter()
            .any(|file| file.live && &file.name[..file.name_len] == name)
        {
            return Err(Error::Exists);
        }
        let (slot, file) = world
            .files
            .iter_mut()
            .enumerate()
            .find(|(_, file)| !file.live && file.generation < u64::MAX)
            .ok_or(Error::NoSpace)?;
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

    pub fn lookup(&self, id: WorldId, name: &[u8]) -> Result<FileId, Error> {
        let world = self.world(id)?;
        let (slot, file) = world
            .files
            .iter()
            .enumerate()
            .find(|(_, file)| file.live && &file.name[..file.name_len] == name)
            .ok_or(Error::NotFound)?;
        Ok(FileId {
            world: id,
            slot,
            generation: file.generation,
        })
    }

    pub fn read(
        &self,
        id: WorldId,
        file: FileId,
        offset: usize,
        out: &mut [u8],
    ) -> Result<usize, Error> {
        let world = self.world(id)?;
        let index = Self::file_index(world, id, file)?;
        let entry = &world.files[index];
        let count = out.len().min(entry.len.saturating_sub(offset));
        if count != 0 {
            let from = Self::start(world, index) + offset;
            out[..count].copy_from_slice(&world.data[from..from + count]);
        }
        Ok(count)
    }

    pub fn write(
        &mut self,
        id: WorldId,
        file: FileId,
        offset: usize,
        bytes: &[u8],
    ) -> Result<usize, Error> {
        let world = self.world_mut(id)?;
        let index = Self::file_index(world, id, file)?;
        if bytes.is_empty() {
            return Ok(0);
        }
        let end = offset.checked_add(bytes.len()).ok_or(Error::NoSpace)?;
        let len = world.files[index].len.max(end);
        Self::resize(world, index, len)?;
        let at = Self::start(world, index) + offset;
        world.data[at..at + bytes.len()].copy_from_slice(bytes);
        Ok(bytes.len())
    }

    pub fn truncate(&mut self, id: WorldId, file: FileId, len: usize) -> Result<(), Error> {
        let world = self.world_mut(id)?;
        let index = Self::file_index(world, id, file)?;
        Self::resize(world, index, len)
    }

    pub fn unlink(&mut self, id: WorldId, file: FileId) -> Result<(), Error> {
        let world = self.world_mut(id)?;
        let index = Self::file_index(world, id, file)?;
        Self::resize(world, index, 0)?;
        let entry = &mut world.files[index];
        entry.name.fill(0);
        entry.name_len = 0;
        entry.live = false;
        Ok(())
    }

    fn start(world: &World<FILES, NAME, BYTES>, index: usize) -> usize {
        world.files[..index].iter().map(|file| file.len).sum()
    }

    fn resize(
        world: &mut World<FILES, NAME, BYTES>,
        index: usize,
        len: usize,
    ) -> Result<(), Error> {
        let old = world.files[index].len;
        let used = (world.used - old).checked_add(len).ok_or(Error::NoSpace)?;
        if used > world.limit || used > BYTES {
            return Err(Error::NoSpace);
        }
        let start = Self::start(world, index);
        let old_end = start + old;
        let new_end = start + len;
        world.data.copy_within(old_end..world.used, new_end);
        if len > old {
            world.data[old_end..new_end].fill(0);
        } else {
            world.data[used..world.used].fill(0);
        }
        world.files[index].len = len;
        world.used = used;
        Ok(())
    }

    fn world(&self, id: WorldId) -> Result<&World<FILES, NAME, BYTES>, Error> {
        self.worlds
            .get(id.slot)
            .filter(|world| world.live && world.generation == id.generation)
            .ok_or(Error::Stale)
    }
    fn world_mut(&mut self, id: WorldId) -> Result<&mut World<FILES, NAME, BYTES>, Error> {
        self.worlds
            .get_mut(id.slot)
            .filter(|world| world.live && world.generation == id.generation)
            .ok_or(Error::Stale)
    }
    fn file_index(
        world: &World<FILES, NAME, BYTES>,
        id: WorldId,
        file: FileId,
    ) -> Result<usize, Error> {
        if file.world != id {
            return Err(Error::Stale);
        }
        world
            .files
            .get(file.slot)
            .filter(|entry| entry.live && entry.generation == file.generation)
            .map(|_| file.slot)
            .ok_or(Error::Stale)
    }
}

impl<const WORLDS: usize, const FILES: usize, const NAME: usize, const BYTES: usize> Default
    for Tmpfs<WORLDS, FILES, NAME, BYTES>
{
    fn default() -> Self {
        Self::new()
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
