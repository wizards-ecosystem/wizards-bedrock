use bedrock_sha256::{Accelerator, Hasher, digest, digest_with};

use crate::{
    BLOCK_BYTES, Block, Digest, Error, FIRST_BLOCK, MAX_IMAGE_BYTES, Medium, Reference, Value,
};

const MAGIC: &[u8; 8] = b"WZMNF001";
const HEADER: usize = 16;
const ENTRY_BYTES: usize = 40;
const FANOUT: u64 = ((BLOCK_BYTES - HEADER) / ENTRY_BYTES) as u64;
const MAX_LEVELS: usize = 9;

#[derive(Clone, Copy, Debug)]
pub(super) struct Layout {
    len: u64,
    chunks: u64,
    offsets: [u64; MAX_LEVELS],
    levels: usize,
    blocks: u64,
}

impl Layout {
    pub(super) fn new(len: u64) -> Result<Self, Error> {
        if len > MAX_IMAGE_BYTES {
            return Err(Error::Bounds);
        }
        let chunks = len.div_ceil(BLOCK_BYTES as u64);
        let mut layout = Self {
            len,
            chunks,
            offsets: [0; MAX_LEVELS],
            levels: 0,
            blocks: 0,
        };
        let mut entries = chunks;
        while entries != 0 {
            layout.offsets[layout.levels] = layout.blocks;
            layout.levels += 1;
            let blocks = entries.div_ceil(FANOUT);
            layout.blocks += blocks;
            if blocks == 1 {
                break;
            }
            entries = blocks;
        }
        Ok(layout)
    }

    pub(super) const fn len(self) -> u64 {
        self.len
    }

    pub(super) const fn chunks(self) -> u64 {
        self.chunks
    }

    pub(super) const fn blocks(self) -> u64 {
        self.blocks
    }

    pub(super) fn chunk_bytes(self, chunk: u64) -> usize {
        let offset = chunk * BLOCK_BYTES as u64;
        (self.len - offset).min(BLOCK_BYTES as u64) as usize
    }

    fn page(self, start: u64, level: usize, ordinal: u64) -> u64 {
        start + self.offsets[level] + ordinal
    }

    fn entries(self, level: usize, ordinal: u64) -> u64 {
        let entries = if level == 0 {
            self.chunks
        } else {
            self.offsets[level] - self.offsets[level - 1]
        };
        (entries - ordinal * FANOUT).min(FANOUT)
    }
}

#[derive(Debug)]
pub(super) struct Builder {
    layout: Layout,
    start: u64,
    frontier: [Reference; MAX_LEVELS],
    root: Reference,
}

impl Builder {
    pub(super) const fn new(layout: Layout, start: u64) -> Self {
        Self {
            layout,
            start,
            frontier: [Reference::EMPTY; MAX_LEVELS],
            root: Reference::EMPTY,
        }
    }

    pub(super) fn record(
        &mut self,
        medium: &mut impl Medium,
        chunk: u64,
        reference: Reference,
        leaf: &mut Block,
        work: &mut Block,
    ) -> Result<(), Error> {
        let mut ordinal = chunk / FANOUT;
        let slot = chunk % FANOUT;
        reference.encode(entry_mut(leaf, slot));
        let count = self.layout.entries(0, ordinal);
        if slot + 1 != count {
            return Ok(());
        }
        let mut child = write(
            medium,
            self.layout.page(self.start, 0, ordinal),
            0,
            count,
            leaf,
        )?;
        for level in 1..self.layout.levels {
            let slot = ordinal % FANOUT;
            ordinal /= FANOUT;
            if slot != 0 {
                self.frontier[level].load(medium, work)?;
            }
            child.encode(entry_mut(work, slot));
            child = write(
                medium,
                self.layout.page(self.start, level, ordinal),
                level,
                slot + 1,
                work,
            )?;
            if slot + 1 != self.layout.entries(level, ordinal) {
                self.frontier[level] = child;
                return Ok(());
            }
        }
        self.root = child;
        Ok(())
    }

    pub(super) const fn root(&self) -> Reference {
        self.root
    }
}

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
        let start = if layout.blocks == 0 {
            if root != Reference::EMPTY {
                return Err(Error::Corrupt);
            }
            0
        } else {
            if !root.present(tail) {
                return Err(Error::Corrupt);
            }
            root.block
                .checked_sub(layout.blocks - 1)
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

    pub(super) const fn len(&self) -> u64 {
        self.layout.len()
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
        for index in 0..self.layout.chunks() {
            if self.chunk(medium, index, scratch, data, Some(&mut hasher))? {
                present += 1;
            }
            let bytes = &data[..self.layout.chunk_bytes(index)];
            sink(index * BLOCK_BYTES as u64, bytes)?;
        }
        if hasher.finish() != digest {
            return Err(Error::Corrupt);
        }
        Ok(present)
    }

    pub(super) fn verify_root(
        &self,
        medium: &mut impl Medium,
        scratch: &mut Block,
    ) -> Result<(), Error> {
        if let Some(level) = self.layout.levels.checked_sub(1) {
            self.load_page(medium, self.root, level, 0, scratch)?;
        }
        Ok(())
    }

    pub(super) fn chunk(
        &mut self,
        medium: &mut impl Medium,
        chunk: u64,
        scratch: &mut Block,
        data: &mut Block,
        stream: Option<&mut Hasher>,
    ) -> Result<bool, Error> {
        if chunk >= self.layout.chunks {
            return Err(Error::Bounds);
        }
        let leaf = chunk / FANOUT;
        if self.loaded_leaf != Some(leaf) {
            self.loaded_leaf = None;
            self.load_leaf(medium, leaf, scratch)?;
            self.loaded_leaf = Some(leaf);
        }
        let reference = Reference::decode(entry(scratch, chunk % FANOUT));
        let bytes = self.layout.chunk_bytes(chunk);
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
        for slot in &mut ordinals[..self.layout.levels] {
            *slot = ordinal;
            ordinal /= FANOUT;
        }
        let mut reference = self.root;
        for (level, &ordinal) in ordinals[..self.layout.levels].iter().enumerate().rev() {
            self.load_page(medium, reference, level, ordinal, scratch)?;
            if level != 0 {
                reference = Reference::decode(entry(scratch, ordinals[level - 1] % FANOUT));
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
        if reference.block != self.layout.page(self.start, level, ordinal) {
            return Err(Error::Corrupt);
        }
        reference.load_with(medium, scratch, self.accelerator)?;
        let count = self.layout.entries(level, ordinal);
        if &scratch[..8] != MAGIC
            || usize::from(scratch[8]) != level
            || u64::from(scratch[9]) != count
        {
            return Err(Error::Corrupt);
        }
        Ok(())
    }
}

fn entry(scratch: &Block, slot: u64) -> &[u8] {
    let start = HEADER + slot as usize * ENTRY_BYTES;
    &scratch[start..start + ENTRY_BYTES]
}

fn entry_mut(scratch: &mut Block, slot: u64) -> &mut [u8] {
    let start = HEADER + slot as usize * ENTRY_BYTES;
    &mut scratch[start..start + ENTRY_BYTES]
}

fn write(
    medium: &mut impl Medium,
    block: u64,
    level: usize,
    count: u64,
    scratch: &mut Block,
) -> Result<Reference, Error> {
    scratch[..8].copy_from_slice(MAGIC);
    scratch[8] = level as u8;
    scratch[9] = count as u8;
    scratch[10..HEADER].fill(0);
    scratch[HEADER + count as usize * ENTRY_BYTES..].fill(0);
    let hash = digest(scratch);
    medium.write(block, scratch)?;
    Ok(Reference { block, hash })
}
