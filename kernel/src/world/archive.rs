use bedrock_sha256::Hasher;
use image_store::Error;
use memory_object::archive::{self, Dictionary, Source, WAYS};
use memory_object::sparse::{self, CHUNK, Store};
use native_abi::PAGE_BYTES;
use native_abi::ring::status;
use wost::mm::pool;
use wost::mm::slab::Blank;

use super::World;
use crate::arena::Pages;
use crate::thread::ThreadContext;

pub(crate) trait Write {
    fn bytes(&mut self, data: &[u8]) -> Result<(), u32>;
    // `place` is where the program sees the page, if a mapping record of it says so.
    fn page(
        &mut self,
        place: Option<u64>,
        read: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Result<(), u32>;

    // Before what is written of the process with this index.
    fn process(&mut self, _: u32) {}

    fn u8(&mut self, value: u8) -> Result<(), u32> {
        self.bytes(&[value])
    }

    fn u32(&mut self, value: u32) -> Result<(), u32> {
        self.bytes(&value.to_le_bytes())
    }

    fn u64(&mut self, value: u64) -> Result<(), u32> {
        self.bytes(&value.to_le_bytes())
    }

    // Which of up to 64 working pages the processor saw used.
    fn accessed(&mut self, word: u64) -> Result<(), u32> {
        self.u64(word)
    }
}

pub(crate) trait Read {
    fn bytes(&mut self, data: &mut [u8]) -> Result<(), u32>;
    fn page_into_zeroed(
        &mut self,
        place: Option<u64>,
        frame: &mut pool::ArenaFrame,
    ) -> Result<(), u32>;

    fn process(&mut self, _: u32) {}

    fn u8(&mut self) -> Result<u8, u32> {
        let mut byte = [0];
        self.bytes(&mut byte)?;
        Ok(byte[0])
    }

    fn u32(&mut self) -> Result<u32, u32> {
        let mut bytes = [0; 4];
        self.bytes(&mut bytes)?;
        Ok(u32::from_le_bytes(bytes))
    }

    fn u64(&mut self) -> Result<u64, u32> {
        let mut bytes = [0; 8];
        self.bytes(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }
}

#[derive(Debug)]
pub(super) struct Receipt {
    pub(super) bytes: u64,
    expanded: u64,
    digest: [u8; 32],
}

pub(super) struct Size(pub(super) u64);

impl Write for Size {
    fn bytes(&mut self, data: &[u8]) -> Result<(), u32> {
        self.0 = self.0.checked_add(data.len() as u64).ok_or(status::LIMIT)?;
        Ok(())
    }

    fn page(&mut self, _: Option<u64>, _: impl FnMut(usize, &mut [u8]) -> bool) -> Result<(), u32> {
        self.0 = self
            .0
            .checked_add((size_of::<u32>() + PAGE_BYTES) as u64)
            .ok_or(status::LIMIT)?;
        Ok(())
    }
}

// The save stream without what the program cannot see or cause: accessed bits come and go with the
// processor and the reclaimer.
pub(super) struct Digest(Hasher);

impl Digest {
    pub(super) fn new() -> Self {
        Self(hasher())
    }

    pub(super) fn finish(self) -> [u8; 32] {
        self.0.finish()
    }
}

impl Write for Digest {
    fn bytes(&mut self, data: &[u8]) -> Result<(), u32> {
        self.0.update(data).map_err(|_| status::LIMIT)
    }

    fn page(
        &mut self,
        _: Option<u64>,
        mut read: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Result<(), u32> {
        let mut bytes = [0; 512];
        for offset in (0..PAGE_BYTES).step_by(bytes.len()) {
            if !read(offset, &mut bytes) {
                return Err(status::BAD_BUFFER);
            }
            Write::bytes(self, &bytes)?;
        }
        Ok(())
    }

    fn accessed(&mut self, _: u64) -> Result<(), u32> {
        Ok(())
    }
}

pub(super) fn hasher() -> Hasher {
    Hasher::with_accelerator(wost::arch::current::sha256::accelerator())
}

const _: () = assert!(
    archive::PAGE == PAGE_BYTES && PAGE_BYTES <= CHUNK * 2,
    "a dictionary page spans at most three archive chunks"
);

struct Offsets(Dictionary);

impl Blank for Offsets {
    const BLANK: Self = Self(Dictionary::EMPTY);
}

struct Chunk([u8; CHUNK]);

impl Blank for Chunk {
    const BLANK: Self = Self([0; CHUNK]);
}

fn part(at: u64, len: usize) -> Option<(u32, core::ops::Range<usize>)> {
    let page = u32::try_from(at / CHUNK as u64).ok()?;
    let start = (at % CHUNK as u64) as usize;
    Some((page, start..start + len.min(CHUNK - start)))
}

// From an offset inside a chunk, `chunk` gives the part before the chunk's end.
impl Store for Pages<Chunk> {
    fn capacity(&self) -> u64 {
        u64::from(self.count()) * CHUNK as u64
    }

    fn chunk(&self, at: u64, len: usize) -> Option<&[u8]> {
        let (page, span) = part(at, len)?;
        Some(&self.get(page)?.0[span])
    }

    fn chunk_mut(&mut self, at: u64, len: usize) -> Option<&mut [u8]> {
        let (page, span) = part(at, len)?;
        Some(&mut self.get_mut(page)?.0[span])
    }

    fn read(&self, mut at: u64, mut into: &mut [u8]) -> bool {
        while !into.is_empty() {
            let Some(from) = self.chunk(at, into.len()) else {
                return false;
            };
            let (now, rest) = into.split_at_mut(from.len());
            now.copy_from_slice(from);
            at += now.len() as u64;
            into = rest;
        }
        true
    }

    fn write(&mut self, mut at: u64, mut bytes: &[u8]) -> bool {
        while !bytes.is_empty() {
            let Some(into) = self.chunk_mut(at, bytes.len()) else {
                return false;
            };
            let (now, rest) = bytes.split_at(into.len());
            into.copy_from_slice(now);
            at += now.len() as u64;
            bytes = rest;
        }
        true
    }
}

pub(super) fn admit_store() -> Result<(), u32> {
    crate::nvme::admit_world_store().map_err(|reason| {
        if matches!(reason, Error::Unclaimed) {
            status::UNAVAILABLE
        } else {
            status::IO
        }
    })
}

pub(super) struct Archive {
    pages: Pages<Chunk>,
    offsets: Pages<Offsets>,
    bytes: u64,
    cursor: u64,
}

impl Archive {
    pub(super) fn new(context: &mut ThreadContext, owner: &World, size: Size) -> Result<Self, u32> {
        let count = u32::try_from(size.0.div_ceil(CHUNK as u64)).map_err(|_| status::LIMIT)?;
        if count > object_pool::PAGES {
            return Err(status::LIMIT);
        }
        let frames = Pages::<Chunk>::frames_for(count) + Pages::<Offsets>::frames_for(1);
        let mut earmark =
            pool::earmark(context, owner.arena(), frames).map_err(|_| status::NO_MEMORY)?;
        Ok(Self {
            pages: Pages::build(&mut earmark, count),
            offsets: Pages::build(&mut earmark, 1),
            bytes: size.0,
            cursor: 0,
        })
    }

    fn check(&self, at: u64, len: usize) -> Result<(), u32> {
        if at > self.bytes || self.bytes - at < len as u64 {
            return Err(status::BAD_BUFFER);
        }
        Ok(())
    }

    fn prefix(&self, at: u64, len: usize) -> Result<&[u8], u32> {
        self.check(at, len)?;
        self.pages.chunk(at, len).ok_or(status::BAD_BUFFER)
    }

    fn fragments(&self, at: u64) -> Result<[&[u8]; 3], u32> {
        let mut parts = [&[][..]; 3];
        let mut done = 0;
        for part in &mut parts {
            if done == PAGE_BYTES {
                break;
            }
            *part = self.prefix(at + done as u64, PAGE_BYTES - done)?;
            done += part.len();
        }
        Ok(parts)
    }

    fn identify(&mut self, at: u64, hash: u64) -> Result<u32, u32> {
        let data = self.fragments(at)?;
        let dictionary = &self.offsets.get(0).ok_or(status::DEAD)?.0;
        if let Some(tag) = dictionary.zero(&data, at, self.bytes) {
            return Ok(tag);
        }
        for way in 0..WAYS {
            let Some(candidate) = dictionary.candidate(hash, way) else {
                break;
            };
            let saved = self.fragments(candidate.1)?;
            if let Some(tag) = dictionary.duplicate(candidate, at, self.bytes, &data, &saved) {
                return Ok(tag);
            }
        }
        self.offsets
            .get_mut(0)
            .ok_or(status::DEAD)?
            .0
            .insert(hash, at, self.bytes)
            .ok_or(status::BAD_BUFFER)
    }

    pub(super) fn finished(&self) -> Result<(), u32> {
        if self.cursor != self.bytes {
            return Err(status::BAD_BUFFER);
        }
        Ok(())
    }

    fn digest(&self) -> Result<[u8; 32], u32> {
        let mut hash = hasher();
        while hash.bytes() < self.bytes {
            let len = (self.bytes - hash.bytes()).min(CHUNK as u64);
            let bytes = self.prefix(hash.bytes(), len as usize)?;
            hash.update(bytes).map_err(|_| status::LIMIT)?;
        }
        Ok(hash.finish())
    }

    pub(super) fn publish(mut self) -> Result<Receipt, u32> {
        self.finished()?;
        let expanded = self.bytes;
        self.bytes = sparse::pack(&mut self.pages, expanded).map_err(|_| status::BAD_BUFFER)?;
        let digest = self.digest()?;
        crate::nvme::save_world(self.bytes, digest, |offset, into| {
            self.cursor = offset;
            Read::bytes(&mut self, into).map_err(|_| Error::Bounds)
        })
        .map_err(|_| status::IO)?;
        Ok(Receipt {
            bytes: self.bytes,
            expanded,
            digest,
        })
    }

    pub(super) fn recover(
        context: &mut ThreadContext,
        owner: &World,
        receipt: &Receipt,
    ) -> Result<Self, u32> {
        if receipt.bytes > receipt.expanded {
            return Err(status::BAD_BUFFER);
        }
        admit_store()?;
        let mut archive = Self::new(context, owner, Size(receipt.expanded))?;
        archive.bytes = receipt.bytes;
        crate::nvme::load_world(receipt.digest, receipt.bytes, |offset, data| {
            if offset != archive.cursor {
                return Err(Error::Bounds);
            }
            Write::bytes(&mut archive, data).map_err(|_| Error::Bounds)
        })
        .map_err(|_| status::IO)?;
        archive.finished()?;
        if receipt.bytes < receipt.expanded {
            sparse::unpack(&mut archive.pages, receipt.bytes, receipt.expanded)
                .map_err(|_| status::BAD_BUFFER)?;
            archive.bytes = receipt.expanded;
        }
        archive.cursor = 0;
        Ok(archive)
    }
}

impl Write for Archive {
    fn bytes(&mut self, data: &[u8]) -> Result<(), u32> {
        self.check(self.cursor, data.len())?;
        if !self.pages.write(self.cursor, data) {
            return Err(status::BAD_BUFFER);
        }
        self.cursor += data.len() as u64;
        Ok(())
    }

    fn page(
        &mut self,
        _: Option<u64>,
        mut read: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Result<(), u32> {
        let header = self.cursor;
        Write::u32(self, 0)?;
        let at = self.cursor;
        let mut hash = 0u64;
        let mut bytes = [0; 512];
        for offset in (0..PAGE_BYTES).step_by(bytes.len()) {
            if !read(offset, &mut bytes) {
                return Err(status::BAD_BUFFER);
            }
            for word in bytes.as_chunks::<8>().0 {
                let value = u64::from_le_bytes(*word);
                hash = (hash ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            }
            Write::bytes(self, &bytes)?;
        }
        let tag = self.identify(at, hash ^ (hash >> 32))?;
        self.cursor = header;
        Write::u32(self, tag)?;
        if archive::is_literal(tag) {
            self.cursor += PAGE_BYTES as u64;
        } else {
            self.bytes -= PAGE_BYTES as u64;
        }
        Ok(())
    }
}

impl Read for Archive {
    fn bytes(&mut self, data: &mut [u8]) -> Result<(), u32> {
        self.check(self.cursor, data.len())?;
        if !self.pages.read(self.cursor, data) {
            return Err(status::BAD_BUFFER);
        }
        self.cursor += data.len() as u64;
        Ok(())
    }

    fn page_into_zeroed(
        &mut self,
        _: Option<u64>,
        frame: &mut pool::ArenaFrame,
    ) -> Result<(), u32> {
        let tag = Read::u32(self)?;
        let source = self
            .offsets
            .get_mut(0)
            .and_then(|offsets| offsets.0.decode(tag, self.cursor, self.bytes))
            .ok_or(status::BAD_BUFFER)?;
        let at = match source {
            Source::Zero => return Ok(()),
            Source::Literal => {
                let at = self.cursor;
                self.cursor += PAGE_BYTES as u64;
                at
            }
            Source::Previous(at) => at,
        };
        let mut done = 0;
        while done < PAGE_BYTES {
            let bytes = self.prefix(at + done as u64, PAGE_BYTES - done)?;
            if !frame.write_at(done, bytes) {
                return Err(status::BAD_BUFFER);
            }
            done += bytes.len();
        }
        Ok(())
    }
}
