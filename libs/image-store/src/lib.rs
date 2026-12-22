#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod reader;
mod root;

use bedrock_sha256::{Accelerator, Hasher, digest, digest_with};
pub use store_publication::{BLOCK_BYTES, Block, Digest, Error};
use store_publication::{Blocks, Chunk, Reference, Stored, Stream};

use reader::Reader;
use root::Root;
use store_publication::index::{self, Key};
use store_publication::manifest::Layout;

pub type Owner = [u8; 32];

// The extent has one lease holder. A successful flush makes preceding completed writes durable.
pub trait Medium {
    fn blocks(&self) -> u64;
    fn read(&mut self, block: u64, into: &mut Block) -> Result<(), Error>;
    fn read_ahead(&mut self, block: u64, _following: u64, into: &mut Block) -> Result<(), Error> {
        self.read(block, into)
    }
    fn write(&mut self, block: u64, data: &Block) -> Result<(), Error>;
    fn flush(&mut self) -> Result<(), Error>;
}

struct Hashed<'a, M>(&'a mut M);

impl<M: Medium> Blocks for Hashed<'_, M> {
    fn digest(&self, data: &Block) -> Digest {
        digest(data)
    }

    fn read(&mut self, block: u64, into: &mut Block) -> Result<(), Error> {
        self.0.read(block, into)
    }

    fn load(&mut self, reference: Reference, into: &mut Block) -> Result<(), Error> {
        load(self.0, reference, into, None)
    }

    fn write(&mut self, block: u64, data: &Block) -> Result<(), Error> {
        self.0.write(block, data)
    }
}

fn load(
    medium: &mut impl Medium,
    reference: Reference,
    into: &mut Block,
    accelerator: Option<Accelerator>,
) -> Result<(), Error> {
    medium.read(reference.block, into)?;
    if digest_with(into, accelerator) != reference.hash {
        return Err(Error::Corrupt);
    }
    Ok(())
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
            current.reset(self.medium, &mut scratch, new_owner)?
        };
        let root = root.writable(self.medium, &mut scratch)?;
        Self::attach(self.medium, new_owner, root)
    }

    pub fn publish(&mut self, image: &[u8]) -> Result<Publication, Error> {
        let len = u64::try_from(image.len()).map_err(|_| Error::Bounds)?;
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
        let (root, publication) =
            publish(self.medium, root, layout, expected, source, &mut scratch)?;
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

    pub fn read_into(
        &mut self,
        digest: Digest,
        len: u64,
        sink: impl FnMut(u64, &[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.read_into_with(digest, len, sink, None)
    }

    pub fn read_into_with(
        &mut self,
        digest: Digest,
        len: u64,
        sink: impl FnMut(u64, &[u8]) -> Result<(), Error>,
        accelerator: Option<Accelerator>,
    ) -> Result<(), Error> {
        let mut scratch = [0; BLOCK_BYTES];
        let root = self.current(&mut scratch)?;
        let reader = image(self.medium, root, digest, &mut scratch)?;
        if reader.len() != len {
            return Err(Error::DigestMismatch);
        }
        reader.with_accelerator(accelerator).stream(
            self.medium,
            digest,
            sink,
            &mut scratch,
            &mut [0; BLOCK_BYTES],
        )?;
        Ok(())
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
        index::verify_root(&mut Hashed(medium), root.index(), root.tail(), &mut scratch)?;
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
    let mut data = [0; BLOCK_BYTES];
    let len = usize::try_from(image_len - offset).unwrap_or(usize::MAX);
    let count = len.min(into.len());
    let mut written = 0;
    let mut position = offset;
    while written < count {
        let chunk = Chunk::containing(image_len, position).ok_or(Error::Bounds)?;
        reader.chunk(medium, &chunk, scratch, &mut data, None)?;
        let start = (position - chunk.offset) as usize;
        let n = (chunk.bytes - start).min(count - written);
        into[written..written + n].copy_from_slice(&data[start..start + n]);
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
        &mut Hashed(medium),
        root.index(),
        root.tail(),
        Key::image(digest),
        scratch,
    )?
    .ok_or(Error::NotFound)?;
    Reader::new(value, root.tail())
}

fn publish(
    medium: &mut impl Medium,
    parent: Root,
    layout: Layout,
    expected: Digest,
    mut source: impl FnMut(u64, &mut [u8]) -> Result<(), Error>,
    scratch: &mut Block,
) -> Result<(Root, Publication), Error> {
    let mut draft = parent.draft(medium.blocks())?;
    let mut data = [0; BLOCK_BYTES];
    let mut publication = Publication {
        digest: expected,
        chunks_written: 0,
        chunks_reused: 0,
    };
    let mut blocks = Hashed(medium);
    // A verified replay needs no source reads.
    if let Some(old) = draft.find(&mut blocks, Key::image(expected), scratch)? {
        if old.len != layout.bytes() {
            return Err(Error::DigestMismatch);
        }
        let reader = Reader::new(old, draft.tail())?;
        publication.chunks_reused =
            reader.stream(blocks.0, expected, |_, _| Ok(()), scratch, &mut data)?;
        return Ok((parent, publication));
    }
    let mut builder = draft.manifest(layout).ok_or(Error::Capacity)?;
    let mut hasher = Hasher::new();
    let mut stream = Stream::new(layout.bytes(), expected);
    while let Some(chunk) = stream
        .next_chunk(hasher.bytes())
        .map_err(|_| Error::Bounds)?
    {
        data.fill(0);
        source(chunk.offset, &mut data[..chunk.bytes])?;
        hasher
            .update(&data[..chunk.bytes])
            .map_err(|_| Error::Bounds)?;
        match draft.record(&mut blocks, &mut builder, &mut data, scratch)? {
            Stored::Sparse => {}
            Stored::Reused => publication.chunks_reused += 1,
            Stored::Written => publication.chunks_written += 1,
        }
    }
    if !stream.complete(hasher.bytes(), hasher.finish()) {
        return Err(Error::DigestMismatch);
    }
    let len = layout.bytes();
    let (tail, index) = draft.finish(&mut blocks, &builder, expected, len, scratch, &mut data)?;
    let root = parent.publish(blocks.0, scratch, tail, index)?;
    Ok((root, publication))
}

#[cfg(test)]
mod tests;
