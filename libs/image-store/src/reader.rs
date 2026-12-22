use bedrock_sha256::{Accelerator, Hasher, digest_with};
use store_publication::index::Value;
use store_publication::manifest::{self, FANOUT, Layout, MAX_LEVELS};
use store_publication::{Chunk, FIRST_BLOCK, Reference, Stream};

use crate::{BLOCK_BYTES, Block, Digest, Error, Medium, load};

#[derive(Debug)]
pub(super) struct Reader {
    accelerator: Option<Accelerator>,
    layout: Layout,
    root: Reference,
    start: u64,
    tail: u64,
    loaded_leaf: Option<u64>,
}

impl Reader {
    pub(super) fn new(value: Value, tail: u64) -> Result<Self, Error> {
        let layout = Layout::new(value.len).map_err(|_| Error::Corrupt)?;
        let root = value.reference;
        let start = if layout.blocks() == 0 {
            if root != Reference::EMPTY {
                return Err(Error::Corrupt);
            }
            0
        } else {
            if !root.present(tail) {
                return Err(Error::Corrupt);
            }
            root.block
                .checked_sub(layout.blocks() - 1)
                .filter(|start| *start >= FIRST_BLOCK)
                .ok_or(Error::Corrupt)?
        };
        Ok(Self {
            layout,
            root,
            start,
            tail,
            loaded_leaf: None,
            accelerator: None,
        })
    }

    pub(super) fn with_accelerator(mut self, accelerator: Option<Accelerator>) -> Self {
        self.accelerator = accelerator;
        self
    }

    pub(super) fn len(&self) -> u64 {
        self.layout.bytes()
    }

    pub(super) fn stream(
        mut self,
        medium: &mut impl Medium,
        digest: Digest,
        mut sink: impl FnMut(u64, &[u8]) -> Result<(), Error>,
        scratch: &mut Block,
        data: &mut Block,
    ) -> Result<u64, Error> {
        let mut present = 0;
        let mut hasher = Hasher::with_accelerator(self.accelerator);
        let mut stream = Stream::new(self.len(), digest);
        while let Some(chunk) = stream
            .next_chunk(hasher.bytes())
            .map_err(|_| Error::Corrupt)?
        {
            if self.chunk(medium, &chunk, scratch, data, Some(&mut hasher))? {
                present += 1;
            }
            sink(chunk.offset, &data[..chunk.bytes])?;
        }
        if !stream.complete(hasher.bytes(), hasher.finish()) {
            return Err(Error::Corrupt);
        }
        Ok(present)
    }

    pub(super) fn verify_root(
        &self,
        medium: &mut impl Medium,
        scratch: &mut Block,
    ) -> Result<(), Error> {
        if let Some(level) = self.layout.levels().checked_sub(1) {
            self.load_page(medium, self.root, level, 0, scratch)?;
        }
        Ok(())
    }

    pub(super) fn chunk(
        &mut self,
        medium: &mut impl Medium,
        chunk: &Chunk,
        scratch: &mut Block,
        data: &mut Block,
        stream: Option<&mut Hasher>,
    ) -> Result<bool, Error> {
        if chunk.index >= self.layout.chunks() {
            return Err(Error::Bounds);
        }
        let leaf = chunk.index / FANOUT;
        if self.loaded_leaf != Some(leaf) {
            self.loaded_leaf = None;
            self.load_leaf(medium, leaf, scratch)?;
            self.loaded_leaf = Some(leaf);
        }
        let reference = manifest::reference(scratch, chunk.index % FANOUT).ok_or(Error::Corrupt)?;
        let bytes = chunk.bytes;
        if store_publication::read_sparse(reference.block, reference.hash, data) {
            if let Some(stream) = stream {
                stream.update(&data[..bytes]).map_err(|_| Error::Bounds)?;
            }
            return Ok(false);
        }
        if !reference.present(self.tail)
            || (self.start..=self.root.block).contains(&reference.block)
        {
            return Err(Error::Corrupt);
        }
        medium.read_ahead(reference.block, self.tail - reference.block - 1, data)?;
        if data[bytes..].iter().any(|&byte| byte != 0) {
            return Err(Error::Corrupt);
        }
        let hash = match stream {
            Some(stream) if bytes == BLOCK_BYTES => {
                stream.update_chunk(data).map_err(|_| Error::Bounds)?
            }
            other => {
                if let Some(stream) = other {
                    stream.update(&data[..bytes]).map_err(|_| Error::Bounds)?;
                }
                digest_with(data, self.accelerator)
            }
        };
        if hash != reference.hash {
            return Err(Error::Corrupt);
        }
        Ok(true)
    }

    fn load_leaf(
        &self,
        medium: &mut impl Medium,
        leaf: u64,
        scratch: &mut Block,
    ) -> Result<(), Error> {
        let mut ordinals = [0; MAX_LEVELS];
        let mut ordinal = leaf;
        for slot in &mut ordinals[..self.layout.levels()] {
            *slot = ordinal;
            ordinal /= FANOUT;
        }
        let mut reference = self.root;
        for (level, &ordinal) in ordinals[..self.layout.levels()].iter().enumerate().rev() {
            self.load_page(medium, reference, level, ordinal, scratch)?;
            if level != 0 {
                reference = manifest::reference(scratch, ordinals[level - 1] % FANOUT)
                    .ok_or(Error::Corrupt)?;
            }
        }
        Ok(())
    }

    fn load_page(
        &self,
        medium: &mut impl Medium,
        reference: Reference,
        level: usize,
        ordinal: u64,
        scratch: &mut Block,
    ) -> Result<(), Error> {
        if self.layout.page(self.start, level, ordinal) != Some(reference.block) {
            return Err(Error::Corrupt);
        }
        load(medium, reference, scratch, self.accelerator)?;
        let count = self.layout.entries(level, ordinal).ok_or(Error::Corrupt)?;
        if !manifest::is_page(scratch, level, count) {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}
