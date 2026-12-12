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
struct File<const NAME: usize, const BYTES: usize> {
    name: [u8; NAME],
    name_len: usize,
    data: [u8; BYTES],
    len: usize,
    generation: u64,
    live: bool,
}

impl<const NAME: usize, const BYTES: usize> File<NAME, BYTES> {
    const EMPTY: Self = Self {
        name: [0; NAME],
        name_len: 0,
        data: [0; BYTES],
        len: 0,
        generation: 0,
        live: false,
    };
}

#[derive(Clone, Copy, Debug)]
struct World<const FILES: usize, const NAME: usize, const BYTES: usize> {
    files: [File<NAME, BYTES>; FILES],
    generation: u64,
    live: bool,
    limit: usize,
    used: usize,
}

impl<const FILES: usize, const NAME: usize, const BYTES: usize> World<FILES, NAME, BYTES> {
    const EMPTY: Self = Self {
        files: [File::EMPTY; FILES],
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
        if byte_limit > FILES.saturating_mul(BYTES) {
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
        for file in &mut world.files {
            file.data.fill(0);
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
        let file = self.file(id, file)?;
        let count = out.len().min(file.len.saturating_sub(offset));
        if count != 0 {
            out[..count].copy_from_slice(&file.data[offset..offset + count]);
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
        let old = world.files[index].len;
        let len = old.max(end);
        let used = world.used.checked_add(len - old).ok_or(Error::NoSpace)?;
        if len > BYTES || used > world.limit {
            return Err(Error::NoSpace);
        }
        let file = &mut world.files[index];
        file.data[old..offset.max(old)].fill(0);
        file.data[offset..end].copy_from_slice(bytes);
        file.len = len;
        world.used = used;
        Ok(bytes.len())
    }

    pub fn truncate(&mut self, id: WorldId, file: FileId, len: usize) -> Result<(), Error> {
        let world = self.world_mut(id)?;
        let index = Self::file_index(world, id, file)?;
        let old = world.files[index].len;
        if len > BYTES {
            return Err(Error::NoSpace);
        }
        let used = (world.used - old).checked_add(len).ok_or(Error::NoSpace)?;
        if used > world.limit {
            return Err(Error::NoSpace);
        }
        let file = &mut world.files[index];
        file.data[old.min(len)..old.max(len)].fill(0);
        file.len = len;
        world.used = used;
        Ok(())
    }

    pub fn unlink(&mut self, id: WorldId, file: FileId) -> Result<(), Error> {
        let world = self.world_mut(id)?;
        let index = Self::file_index(world, id, file)?;
        let file = &mut world.files[index];
        world.used -= file.len;
        file.data.fill(0);
        file.name.fill(0);
        file.name_len = 0;
        file.len = 0;
        file.live = false;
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
    fn file(&self, id: WorldId, file: FileId) -> Result<&File<NAME, BYTES>, Error> {
        let world = self.world(id)?;
        let index = Self::file_index(world, id, file)?;
        Ok(&world.files[index])
    }
}

impl<const WORLDS: usize, const FILES: usize, const NAME: usize, const BYTES: usize> Default
    for Tmpfs<WORLDS, FILES, NAME, BYTES>
{
    fn default() -> Self {
        Self::new()
    }
}
