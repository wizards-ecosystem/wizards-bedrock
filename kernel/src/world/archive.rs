use bedrock_sha256::Hasher;
use image_store::Error;
use memory_object::archive::{self, Dictionary, Source, WAYS};
use memory_object::sparse::{self, CHUNK};
use native_abi::PAGE_BYTES;
use native_abi::ring::status;
use wost::mm::pool;
use wost::mm::slab::Blank;

use super::World;
use crate::arena::Pages;
use crate::thread::ThreadContext;

pub(crate) trait Write {
    fn bytes(&mut self, data: &[u8]) -> Result<(), u32>;
    fn page(&mut self, read: impl FnMut(usize, &mut [u8]) -> bool) -> Result<(), u32>;

    fn u8(&mut self, value: u8) -> Result<(), u32> {
        self.bytes(&[value])
    }

    fn u32(&mut self, value: u32) -> Result<(), u32> {
        self.bytes(&value.to_le_bytes())
    }

    fn u64(&mut self, value: u64) -> Result<(), u32> {
        self.bytes(&value.to_le_bytes())
    }
}

pub(crate) trait Read {
    fn bytes(&mut self, data: &mut [u8]) -> Result<(), u32>;
    fn page(&mut self, write: impl FnMut(usize, &[u8]) -> bool) -> Result<(), u32>;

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

    fn page(&mut self, _: impl FnMut(usize, &mut [u8]) -> bool) -> Result<(), u32> {
        self.0 = self
            .0
            .checked_add((size_of::<u32>() + PAGE_BYTES) as u64)
            .ok_or(status::LIMIT)?;
        Ok(())
    }
}

const SPARSE: &[u8; 8] = b"WZSPARS1";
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

    fn span(&self, at: u64, len: usize) -> Result<(u32, core::ops::Range<usize>), u32> {
        if at > self.bytes || self.bytes - at < len as u64 {
            return Err(status::BAD_BUFFER);
        }
        let page = u32::try_from(at / CHUNK as u64).map_err(|_| status::LIMIT)?;
        let start = (at % CHUNK as u64) as usize;
        Ok((page, start..start + len.min(CHUNK - start)))
    }

    fn prefix(&self, at: u64, len: usize) -> Result<&[u8], u32> {
        let (page, span) = self.span(at, len)?;
        Ok(&self.pages.get(page).ok_or(status::BAD_BUFFER)?.0[span])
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
        let mut hash = Hasher::with_accelerator(wost::arch::current::sha256::accelerator());
        while hash.bytes() < self.bytes {
            let len = (self.bytes - hash.bytes()).min(CHUNK as u64);
            let bytes = self.prefix(hash.bytes(), len as usize)?;
            hash.update(bytes).map_err(|_| status::LIMIT)?;
        }
        Ok(hash.finish())
    }

    fn pack(&mut self) -> Result<(), u32> {
        let mut buffer = [0u8; CHUNK];
        let mut last = 0u32;
        let mut at = 0;
        self.cursor = 0;
        while at < self.bytes {
            let len = (self.bytes - at).min(CHUNK as u64) as usize;
            let source = self.prefix(at, len)?;
            let (mask, n) = if len == CHUNK {
                sparse::encode(source, &mut buffer).ok_or(status::BAD_BUFFER)?
            } else {
                buffer[..len].copy_from_slice(source);
                (0, len)
            };
            let next =
                sparse::placement(at, len, self.cursor, n, mask).ok_or(status::BAD_BUFFER)?;
            Write::bytes(self, &buffer[..n])?;
            if mask != 0 {
                Write::u32(self, last)?;
                Write::u32(self, n as u32)?;
                Write::u64(self, mask)?;
                last = u32::try_from(at / CHUNK as u64 + 1).map_err(|_| status::LIMIT)?;
            }
            if self.cursor != next {
                return Err(status::BAD_BUFFER);
            }
            at += len as u64;
        }
        if last != 0 {
            Write::bytes(self, SPARSE)?;
            Write::u64(self, self.bytes)?;
            Write::u32(self, last)?;
        }
        self.bytes = self.cursor;
        Ok(())
    }

    fn unpack(&mut self, expanded: u64) -> Result<(), u32> {
        let mut end = self
            .bytes
            .checked_sub(sparse::FOOTER)
            .ok_or(status::BAD_BUFFER)?;
        self.cursor = end;
        let mut magic = [0; 8];
        Read::bytes(self, &mut magic)?;
        if &magic != SPARSE || Read::u64(self)? != expanded {
            return Err(status::BAD_BUFFER);
        }
        let mut last = Read::u32(self)?;
        if last == 0 || u64::from(last) > expanded / CHUNK as u64 {
            return Err(status::BAD_BUFFER);
        }
        let mut buffer = [0u8; CHUNK];
        let mut raw = expanded;
        while raw > 0 {
            let len = ((raw - 1) % CHUNK as u64 + 1) as usize;
            let at = raw - len as u64;
            let page = u32::try_from(at / CHUNK as u64).map_err(|_| status::LIMIT)?;
            let (payload, n, mask) = if last == page + 1 {
                let trailer = end.checked_sub(sparse::TRAILER).ok_or(status::BAD_BUFFER)?;
                self.cursor = trailer;
                let previous = Read::u32(self)?;
                let n = Read::u32(self)? as usize;
                let mask = Read::u64(self)?;
                if mask == 0 || previous >= last {
                    return Err(status::BAD_BUFFER);
                }
                last = previous;
                (trailer, n, mask)
            } else {
                (end, len, 0)
            };
            let start = payload.checked_sub(n as u64).ok_or(status::BAD_BUFFER)?;
            if sparse::placement(at, len, start, n, mask) != Some(end) {
                return Err(status::BAD_BUFFER);
            }
            self.cursor = start;
            Read::bytes(self, &mut buffer[..n])?;
            let dst = &mut self.pages.get_mut(page).ok_or(status::BAD_BUFFER)?.0[..len];
            if mask == 0 {
                dst.copy_from_slice(&buffer[..n]);
            } else if !sparse::decode(mask, &buffer[..n], dst) {
                return Err(status::BAD_BUFFER);
            }
            raw = at;
            end = start;
        }
        if end != 0 || last != 0 {
            return Err(status::BAD_BUFFER);
        }
        self.bytes = expanded;
        Ok(())
    }

    pub(super) fn publish(mut self) -> Result<Receipt, u32> {
        self.finished()?;
        let expanded = self.bytes;
        self.pack()?;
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
            archive.unpack(receipt.expanded)?;
        }
        archive.cursor = 0;
        Ok(archive)
    }
}

impl Write for Archive {
    fn bytes(&mut self, mut data: &[u8]) -> Result<(), u32> {
        while !data.is_empty() {
            let (page, span) = self.span(self.cursor, data.len())?;
            let into = &mut self.pages.get_mut(page).ok_or(status::BAD_BUFFER)?.0[span];
            let n = into.len();
            into.copy_from_slice(&data[..n]);
            data = &data[n..];
            self.cursor += n as u64;
        }
        Ok(())
    }

    fn page(&mut self, mut read: impl FnMut(usize, &mut [u8]) -> bool) -> Result<(), u32> {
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
    fn bytes(&mut self, mut data: &mut [u8]) -> Result<(), u32> {
        while !data.is_empty() {
            let from = self.prefix(self.cursor, data.len())?;
            let n = from.len();
            data[..n].copy_from_slice(from);
            data = &mut data[n..];
            self.cursor += n as u64;
        }
        Ok(())
    }

    fn page(&mut self, mut write: impl FnMut(usize, &[u8]) -> bool) -> Result<(), u32> {
        let tag = Read::u32(self)?;
        let source = self
            .offsets
            .get_mut(0)
            .and_then(|offsets| offsets.0.decode(tag, self.cursor, self.bytes))
            .ok_or(status::BAD_BUFFER)?;
        let at = match source {
            Source::Zero => {
                const ZERO: [u8; 512] = [0; 512];
                for offset in (0..PAGE_BYTES).step_by(ZERO.len()) {
                    if !write(offset, &ZERO) {
                        return Err(status::BAD_BUFFER);
                    }
                }
                return Ok(());
            }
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
            if !write(done, bytes) {
                return Err(status::BAD_BUFFER);
            }
            done += bytes.len();
        }
        Ok(())
    }
}
