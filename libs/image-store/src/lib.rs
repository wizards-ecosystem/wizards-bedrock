#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod index;
mod manifest;
mod root;

use bedrock_sha256::{Hasher, digest};
use core::fmt;
use index::{Key, Value};
use manifest::{Builder, Layout, Reader};
use root::Root;

pub const BLOCK_BYTES: usize = 4096;
pub type Block = [u8; BLOCK_BYTES];
pub type Digest = [u8; 32];
pub type Owner = [u8; 32];

const FIRST_BLOCK: u64 = 2;
const MAX_IMAGE_BYTES: u64 = u64::MAX / 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Io,
    Corrupt,
    Capacity,
    Unclaimed,
    WrongOwner,
    NotFound,
    Bounds,
    DigestMismatch,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Io => "image store I/O failed",
            Self::Corrupt => "inconsistent image store",
            Self::Capacity => "image store capacity exhausted",
            Self::Unclaimed => "image store has no owner",
            Self::WrongOwner => "image store belongs to another owner",
            Self::NotFound => "image digest is absent",
            Self::Bounds => "image or transfer is out of range",
            Self::DigestMismatch => "image bytes do not match the supplied digest",
        })
    }
}

impl core::error::Error for Error {}

// The extent has one lease holder. A successful flush makes preceding completed writes durable.
pub trait Medium {
    fn blocks(&self) -> u64;
    fn read(&mut self, block: u64, into: &mut Block) -> Result<(), Error>;
    fn write(&mut self, block: u64, data: &Block) -> Result<(), Error>;
    fn flush(&mut self) -> Result<(), Error>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Publication {
    pub digest: Digest,
    pub chunks_written: u64,
    pub chunks_reused: u64,
}

#[derive(Debug)]
pub struct Store<'a, M> {
    medium: &'a mut M,
    owner: Owner,
    root: Option<Root>,
}

impl<'a, M: Medium> Store<'a, M> {
    pub fn open(medium: &'a mut M, owner: Owner) -> Result<Self, Error> {
        let root = Root::recover(medium, &mut [0; BLOCK_BYTES], None)?;
        Self::attach(medium, owner, root)
    }

    pub fn claim(medium: &'a mut M, owner: Owner) -> Result<Self, Error> {
        let root = Root::recover(medium, &mut [0; BLOCK_BYTES], Some(owner))?;
        Self::attach(medium, owner, root)
    }

    fn attach(medium: &'a mut M, owner: Owner, root: Root) -> Result<Self, Error> {
        root.check_owner(owner)?;
        Ok(Self {
            medium,
            owner,
            root: Some(root),
        })
    }

    fn current(&mut self, scratch: &mut Block) -> Result<Root, Error> {
        if let Some(root) = self.root {
            return Ok(root);
        }
        let root = Root::recover(self.medium, scratch, None)?;
        root.check_owner(self.owner)?;
        self.root = Some(root);
        Ok(root)
    }

    pub fn reassign(mut self, new_owner: Owner) -> Result<Self, Error> {
        let mut scratch = [0; BLOCK_BYTES];
        let current = self.current(&mut scratch)?;
        let root = if self.owner == new_owner {
            current
        } else {
            current
                .successor(new_owner, FIRST_BLOCK, Reference::EMPTY)?
                .commit(self.medium, &mut scratch)?
        };
        let root = root.writable(self.medium, &mut scratch)?;
        Self::attach(self.medium, new_owner, root)
    }

    pub fn publish(&mut self, image: &[u8]) -> Result<Publication, Error> {
        let len = u64::try_from(image.len()).map_err(|_| Error::Bounds)?;
        if len > MAX_IMAGE_BYTES {
            return Err(Error::Bounds);
        }
        self.publish_from(len, digest(image), |offset, into| {
            let start = usize::try_from(offset).map_err(|_| Error::Bounds)?;
            into.copy_from_slice(&image[start..start + into.len()]);
            Ok(())
        })
    }

    pub fn publish_from(
        &mut self,
        len: u64,
        expected: Digest,
        source: impl FnMut(u64, &mut [u8]) -> Result<(), Error>,
    ) -> Result<Publication, Error> {
        let layout = Layout::new(len)?;
        let mut scratch = [0; BLOCK_BYTES];
        let root = self.current(&mut scratch)?;
        // A lost reply may leave either generation durable. Recover it before the next write.
        self.root = None;
        let root = root.writable(self.medium, &mut scratch)?;
        let mut transaction = Transaction::new(root, self.medium.blocks());
        let (root, publication) =
            transaction.publish(self.medium, layout, expected, source, &mut scratch)?;
        self.root = Some(root);
        Ok(publication)
    }

    pub fn len(&mut self, digest: Digest) -> Result<u64, Error> {
        let mut scratch = [0; BLOCK_BYTES];
        let root = self.current(&mut scratch)?;
        image_len(self.medium, root, digest, &mut scratch)
    }

    pub fn read(&mut self, digest: Digest, offset: u64, into: &mut [u8]) -> Result<usize, Error> {
        let mut scratch = [0; BLOCK_BYTES];
        let root = self.current(&mut scratch)?;
        read(self.medium, root, digest, offset, into, &mut scratch)
    }
}

#[derive(Debug)]
pub struct ReadOnly {
    root: Root,
}

impl ReadOnly {
    // The caller keeps the same extent protected from mutation for the lifetime of the view.
    pub fn open(medium: &mut impl Medium, owner: Owner) -> Result<Self, Error> {
        let mut scratch = [0; BLOCK_BYTES];
        let root = Root::read(medium, &mut scratch, None)?;
        root.check_owner(owner)?;
        index::verify_root(medium, root.index(), root.tail(), &mut scratch)?;
        Ok(Self { root })
    }

    pub fn len(&self, medium: &mut impl Medium, digest: Digest) -> Result<u64, Error> {
        image_len(medium, self.root, digest, &mut [0; BLOCK_BYTES])
    }

    pub fn read(
        &self,
        medium: &mut impl Medium,
        digest: Digest,
        offset: u64,
        into: &mut [u8],
    ) -> Result<usize, Error> {
        read(
            medium,
            self.root,
            digest,
            offset,
            into,
            &mut [0; BLOCK_BYTES],
        )
    }
}

fn image_len(
    medium: &mut impl Medium,
    root: Root,
    digest: Digest,
    scratch: &mut Block,
) -> Result<u64, Error> {
    let reader = image(medium, root, digest, scratch)?;
    reader.verify_root(medium, scratch)?;
    Ok(reader.len())
}

fn read(
    medium: &mut impl Medium,
    root: Root,
    digest: Digest,
    offset: u64,
    into: &mut [u8],
    scratch: &mut Block,
) -> Result<usize, Error> {
    let mut reader = image(medium, root, digest, scratch)?;
    let image_len = reader.len();
    if offset >= image_len || into.is_empty() {
        return Ok(0);
    }
    let mut chunk = [0; BLOCK_BYTES];
    let len = usize::try_from(image_len - offset).unwrap_or(usize::MAX);
    let count = len.min(into.len());
    let mut written = 0;
    let mut position = offset;
    while written < count {
        let index = position / BLOCK_BYTES as u64;
        reader.chunk(medium, index, scratch, &mut chunk)?;
        let start = (position % BLOCK_BYTES as u64) as usize;
        let n = (BLOCK_BYTES - start).min(count - written);
        into[written..written + n].copy_from_slice(&chunk[start..start + n]);
        written += n;
        position += n as u64;
    }
    Ok(written)
}

fn image(
    medium: &mut impl Medium,
    root: Root,
    digest: Digest,
    scratch: &mut Block,
) -> Result<Reader, Error> {
    let value = index::find(
        medium,
        root.index(),
        root.tail(),
        Key::image(digest),
        scratch,
    )?
    .ok_or(Error::NotFound)?;
    Reader::new(value, root.tail())
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Reference {
    block: u64,
    hash: Digest,
}

impl Reference {
    const EMPTY: Self = Self {
        block: 0,
        hash: [0; 32],
    };

    fn present(self, tail: u64) -> bool {
        (FIRST_BLOCK..tail).contains(&self.block)
    }

    fn optional(self, tail: u64) -> bool {
        self == Self::EMPTY || self.present(tail)
    }

    fn load(self, medium: &mut impl Medium, into: &mut Block) -> Result<(), Error> {
        medium.read(self.block, into)?;
        if digest(into) != self.hash {
            return Err(Error::Corrupt);
        }
        Ok(())
    }

    fn decode(bytes: &[u8]) -> Self {
        let mut hash = [0; 32];
        hash.copy_from_slice(&bytes[8..40]);
        Self {
            block: number(bytes),
            hash,
        }
    }

    fn encode(self, into: &mut [u8]) {
        put_number(into, self.block);
        into[8..40].copy_from_slice(&self.hash);
    }
}

fn number(bytes: &[u8]) -> u64 {
    let mut encoded = [0; 8];
    encoded.copy_from_slice(&bytes[..8]);
    u64::from_le_bytes(encoded)
}

fn put_number(into: &mut [u8], number: u64) {
    into[..8].copy_from_slice(&number.to_le_bytes());
}

#[derive(Debug)]
struct Allocation {
    floor: u64,
    tail: u64,
    limit: u64,
}

impl Allocation {
    fn take(&mut self, blocks: u64) -> Result<u64, Error> {
        let start = self.tail;
        self.tail = start
            .checked_add(blocks)
            .filter(|tail| *tail <= self.limit)
            .ok_or(Error::Capacity)?;
        Ok(start)
    }

    fn replace(&mut self, block: u64) -> Result<u64, Error> {
        // Only the current transaction may rewrite an index block in place.
        if (self.floor..self.tail).contains(&block) {
            Ok(block)
        } else {
            self.take(1)
        }
    }
}

#[derive(Debug)]
struct Transaction {
    parent: Root,
    allocation: Allocation,
    index: Reference,
}

impl Transaction {
    fn new(parent: Root, blocks: u64) -> Self {
        Self {
            parent,
            allocation: Allocation {
                floor: parent.tail(),
                tail: parent.tail(),
                limit: blocks,
            },
            index: parent.index(),
        }
    }

    fn publish(
        &mut self,
        medium: &mut impl Medium,
        layout: Layout,
        expected: Digest,
        mut source: impl FnMut(u64, &mut [u8]) -> Result<(), Error>,
        scratch: &mut Block,
    ) -> Result<(Root, Publication), Error> {
        let key = Key::image(expected);
        let mut data = [0; BLOCK_BYTES];
        let mut publication = Publication {
            digest: expected,
            chunks_written: 0,
            chunks_reused: 0,
        };
        // A verified replay needs no source reads.
        if let Some(old) = self.find(medium, key, scratch)? {
            if old.len != layout.len() {
                return Err(Error::DigestMismatch);
            }
            let mut reader = Reader::new(old, self.allocation.tail)?;
            let mut hasher = Hasher::new();
            for chunk in 0..layout.chunks() {
                if reader.chunk(medium, chunk, scratch, &mut data)? {
                    publication.chunks_reused += 1;
                }
                hasher
                    .update(&data[..layout.chunk_bytes(chunk)])
                    .map_err(|_| Error::Bounds)?;
            }
            if hasher.finish() != expected {
                return Err(Error::Corrupt);
            }
            return Ok((self.parent, publication));
        }
        let start = self.allocation.take(layout.blocks())?;
        let mut manifest = [0; BLOCK_BYTES];
        let mut builder = Builder::new(layout, start);
        let mut hasher = Hasher::new();
        for chunk in 0..layout.chunks() {
            data.fill(0);
            let bytes = layout.chunk_bytes(chunk);
            source(chunk * BLOCK_BYTES as u64, &mut data[..bytes])?;
            hasher.update(&data[..bytes]).map_err(|_| Error::Bounds)?;
            let (reference, reused) = self.put_chunk(medium, &mut data, scratch)?;
            if reused {
                publication.chunks_reused += 1;
            } else if reference != Reference::EMPTY {
                publication.chunks_written += 1;
            }
            builder.record(medium, chunk, reference, &mut manifest, scratch)?;
        }
        if hasher.finish() != expected {
            return Err(Error::DigestMismatch);
        }
        let reference = builder.root();
        self.insert(
            medium,
            key,
            Value {
                reference,
                len: layout.len(),
            },
            scratch,
            &mut data,
        )?;
        let root = self
            .parent
            .successor(self.parent.owner(), self.allocation.tail, self.index)?
            .commit(medium, scratch)?;
        Ok((root, publication))
    }

    fn put_chunk(
        &mut self,
        medium: &mut impl Medium,
        data: &mut Block,
        scratch: &mut Block,
    ) -> Result<(Reference, bool), Error> {
        if *data == [0; BLOCK_BYTES] {
            return Ok((Reference::EMPTY, false));
        }
        let hash = digest(data);
        let key = Key::chunk(hash);
        if let Some(old) = self.find(medium, key, scratch)? {
            if old.len != 0
                || old.reference.hash != hash
                || !old.reference.present(self.allocation.tail)
            {
                return Err(Error::Corrupt);
            }
            medium.read(old.reference.block, scratch)?;
            if scratch != data {
                return Err(Error::Corrupt);
            }
            return Ok((old.reference, true));
        }
        let reference = Reference {
            block: self.allocation.take(1)?,
            hash,
        };
        medium.write(reference.block, data)?;
        self.insert(medium, key, Value { reference, len: 0 }, scratch, data)?;
        Ok((reference, false))
    }

    fn find(
        &self,
        medium: &mut impl Medium,
        key: Key,
        scratch: &mut Block,
    ) -> Result<Option<Value>, Error> {
        index::find(medium, self.index, self.allocation.tail, key, scratch)
    }

    fn insert(
        &mut self,
        medium: &mut impl Medium,
        key: Key,
        value: Value,
        scratch: &mut Block,
        extra: &mut Block,
    ) -> Result<(), Error> {
        self.index = index::insert(
            medium,
            self.index,
            &mut self.allocation,
            (key, value),
            scratch,
            extra,
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
