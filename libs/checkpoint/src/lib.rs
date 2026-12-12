#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use bedrock_sha256::digest;
use core::fmt;

pub type Sector = [u8; 512];
pub const CHUNKS: usize = 12;
pub const SECTORS: usize = 2 + 2 * CHUNKS;

const MAGIC: &[u8; 8] = b"WZROOT01";
const ROOT_HASH: usize = 480;
const COUNT: usize = 48;
const SLOTS: usize = COUNT + 1;
const HASHES: usize = SLOTS + CHUNKS;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Error {
    Io,
    Corrupt,
    Conflict,
    Capacity,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Io => "checkpoint I/O failed",
            Self::Corrupt => "inconsistent checkpoint",
            Self::Conflict => "checkpoint already has a different successor",
            Self::Capacity => "checkpoint capacity exhausted",
        })
    }
}

impl core::error::Error for Error {}

// One exclusively fenced extent. A successful flush covers every preceding completed write.
pub trait Medium {
    fn read(&mut self, sector: u8) -> Result<Sector, Error>;
    fn write(&mut self, sector: u8, data: &Sector) -> Result<(), Error>;
    fn flush(&mut self) -> Result<(), Error>;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Head {
    pub revision: u64,
    pub content: [u8; 32],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Commit {
    Published { head: Head, written: u8 },
    Replayed(Head),
}

#[derive(Debug)]
struct Root(Sector);

impl Root {
    fn parse(bytes: Sector, slot: u8) -> Option<Self> {
        let root = Self(bytes);
        if &root.0[..8] != MAGIC
            || root.len() > CHUNKS
            || root.revision() == 0
            || root.revision() % 2 != u64::from(slot)
            || root.0[ROOT_HASH..] != digest(&root.0[..ROOT_HASH])
            || root
                .slots()
                .iter()
                .any(|&s| s != 0 && !(2..SECTORS as u8).contains(&s))
        {
            return None;
        }
        Some(root)
    }

    fn prepare(parent: Option<Head>, chunks: &[Sector]) -> Result<Self, Error> {
        if chunks.len() > CHUNKS {
            return Err(Error::Capacity);
        }
        let revision = match parent {
            None => 1,
            Some(head) => head.revision.checked_add(1).ok_or(Error::Capacity)?,
        };
        let mut root = Self([0; 512]);
        root.0[..8].copy_from_slice(MAGIC);
        root.0[8..16].copy_from_slice(&revision.to_le_bytes());
        if let Some(head) = parent {
            root.0[16..48].copy_from_slice(&head.content);
        }
        root.0[COUNT] = chunks.len() as u8;
        for (index, chunk) in chunks.iter().enumerate() {
            let start = HASHES + index * 32;
            root.0[start..start + 32].copy_from_slice(&digest(chunk));
        }
        Ok(root)
    }

    fn revision(&self) -> u64 {
        let mut revision = [0; 8];
        revision.copy_from_slice(&self.0[8..16]);
        u64::from_le_bytes(revision)
    }

    fn len(&self) -> usize {
        usize::from(self.0[COUNT])
    }

    fn slots(&self) -> &[u8] {
        &self.0[SLOTS..SLOTS + self.len()]
    }

    fn hash(&self, index: usize) -> &[u8] {
        let start = HASHES + index * 32;
        &self.0[start..start + 32]
    }

    fn head(&self) -> Head {
        Head {
            revision: self.revision(),
            content: digest(&self.0[HASHES..HASHES + self.len() * 32]),
        }
    }

    fn follows(&self, previous: &Self) -> bool {
        previous.revision().checked_add(1) == Some(self.revision())
            && self.0[16..48] == previous.head().content
    }

    fn find(&self, hash: &[u8], end: usize) -> Option<u8> {
        (0..end)
            .find(|&i| self.hash(i) == hash)
            .map(|i| self.slots()[i])
    }

    fn read(&self, medium: &mut impl Medium, index: usize) -> Result<Sector, Error> {
        let bytes = match self.slots()[index] {
            0 => [0; 512],
            slot => medium.read(slot)?,
        };
        if digest(&bytes) != self.hash(index) {
            return Err(Error::Corrupt);
        }
        Ok(bytes)
    }
}

// A previous interrupted publish may still be visible only in the controller's cache.
// Stabilize it before recycling any sector or reporting a successful replay.
fn recover(medium: &mut impl Medium) -> Result<Option<Root>, Error> {
    medium.flush()?;
    let even = medium.read(0)?;
    let odd = medium.read(1)?;
    let winner = match (Root::parse(even, 0), Root::parse(odd, 1)) {
        (Some(a), Some(b)) if a.follows(&b) => a,
        (Some(a), Some(b)) if b.follows(&a) => b,
        (Some(root), None) | (None, Some(root)) => root,
        (None, None) if even == [0; 512] && odd == [0; 512] => return Ok(None),
        _ => return Err(Error::Corrupt),
    };
    Ok(Some(winner))
}

pub fn restore(
    medium: &mut impl Medium,
    into: &mut [Sector],
) -> Result<Option<(Head, usize)>, Error> {
    let Some(root) = recover(medium)? else {
        return Ok(None);
    };
    let Some(output) = into.get_mut(..root.len()) else {
        return Err(Error::Capacity);
    };
    for (index, chunk) in output.iter_mut().enumerate() {
        *chunk = root.read(medium, index)?;
    }
    Ok(Some((root.head(), root.len())))
}

// Parent and content together identify the operation. A lost answer can be retried verbatim.
pub fn publish(
    medium: &mut impl Medium,
    parent: Option<Head>,
    chunks: &[Sector],
) -> Result<Commit, Error> {
    let mut next = Root::prepare(parent, chunks)?;
    let previous = recover(medium)?;
    let head = next.head();
    let current = previous.as_ref().map(Root::head);
    if current != parent {
        let Some(old) = previous.as_ref() else {
            return Err(Error::Conflict);
        };
        if current != Some(head) || old.0[16..48] != next.0[16..48] {
            return Err(Error::Conflict);
        }
        for index in 0..old.len() {
            old.read(medium, index)?;
        }
        return Ok(Commit::Replayed(head));
    }

    let mut occupied = 0b11_u32;
    if let Some(old) = &previous {
        for &slot in old.slots() {
            occupied |= 1 << slot;
        }
    }
    let mut written = 0;
    for (index, chunk) in chunks.iter().enumerate() {
        let hash = next.hash(index);
        let slot = if *chunk == [0; 512] {
            0
        } else if let Some(slot) = next.find(hash, index) {
            slot
        } else if let Some(old) = &previous
            && let Some(slot) = old.find(hash, old.len())
        {
            if slot == 0 || medium.read(slot)? != *chunk {
                return Err(Error::Corrupt);
            }
            slot
        } else {
            // Two full generations fit, so a changed chunk never overwrites the current head.
            let slot = occupied.trailing_ones() as u8;
            if usize::from(slot) >= SECTORS {
                return Err(Error::Capacity);
            }
            medium.write(slot, chunk)?;
            occupied |= 1 << slot;
            written += 1;
            slot
        };
        next.0[SLOTS + index] = slot;
    }
    let hash = digest(&next.0[..ROOT_HASH]);
    next.0[ROOT_HASH..].copy_from_slice(&hash);
    if written != 0 {
        medium.flush()?;
    }
    medium.write((head.revision % 2) as u8, &next.0)?;
    medium.flush()?;
    Ok(Commit::Published { head, written })
}

#[cfg(test)]
mod tests;
