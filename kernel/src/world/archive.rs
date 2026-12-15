use bedrock_sha256::Hasher;
use image_store::Error;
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

const CHUNK: usize = 3968;
const LITERAL: u32 = 1 << 31;
const SETS: usize = 112;
const WAYS: usize = 4;

struct Offsets([u64; SETS * WAYS]);

impl Blank for Offsets {
    const BLANK: Self = Self([0; SETS * WAYS]);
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

    fn equal_pages(&self, left: u64, right: u64) -> Result<bool, u32> {
        let mut done = 0;
        while done < PAGE_BYTES {
            let a = self.prefix(left + done as u64, PAGE_BYTES - done)?;
            let b = self.prefix(right + done as u64, a.len())?;
            if &a[..b.len()] != b {
                return Ok(false);
            }
            done += b.len();
        }
        Ok(true)
    }

    fn identify(&mut self, at: u64, hash: u64) -> Result<u32, u32> {
        let base = (hash % SETS as u64) as usize * WAYS;
        let mut slot = base + (hash / SETS as u64 % WAYS as u64) as usize;
        let offsets = self.offsets.get(0).ok_or(status::DEAD)?;
        for i in base..base + WAYS {
            let previous = offsets.0[i];
            if previous == 0 {
                slot = i;
                break;
            }
            if self.equal_pages(previous, at)? {
                return Ok(i as u32 + 1);
            }
        }
        self.offsets.get_mut(0).ok_or(status::DEAD)?.0[slot] = at;
        Ok(LITERAL | (slot as u32 + 1))
    }

    pub(super) fn finished(&self) -> Result<(), u32> {
        if self.cursor != self.bytes {
            return Err(status::BAD_BUFFER);
        }
        Ok(())
    }

    fn digest(&self) -> Result<[u8; 32], u32> {
        let mut hash = Hasher::new();
        while hash.bytes() < self.bytes {
            let len = (self.bytes - hash.bytes()).min(CHUNK as u64);
            let bytes = self.prefix(hash.bytes(), len as usize)?;
            hash.update(bytes).map_err(|_| status::LIMIT)?;
        }
        Ok(hash.finish())
    }

    pub(super) fn publish(mut self) -> Result<Receipt, u32> {
        self.finished()?;
        let digest = self.digest()?;
        crate::nvme::save_world(self.bytes, digest, |offset, into| {
            self.cursor = offset;
            Read::bytes(&mut self, into).map_err(|_| Error::Bounds)
        })
        .map_err(|_| status::IO)?;
        Ok(Receipt {
            bytes: self.bytes,
            digest,
        })
    }

    pub(super) fn recover(
        context: &mut ThreadContext,
        owner: &World,
        receipt: &Receipt,
    ) -> Result<Self, u32> {
        let mut archive = Self::new(context, owner, Size(receipt.bytes))?;
        crate::nvme::load_world(receipt.digest, receipt.bytes, |offset, data| {
            if offset != archive.cursor {
                return Err(Error::Bounds);
            }
            Write::bytes(&mut archive, data).map_err(|_| Error::Bounds)
        })
        .map_err(|_| status::IO)?;
        archive.finished()?;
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
        let mut nonzero = 0;
        let mut bytes = [0; 512];
        for offset in (0..PAGE_BYTES).step_by(bytes.len()) {
            if !read(offset, &mut bytes) {
                return Err(status::BAD_BUFFER);
            }
            for word in bytes.as_chunks::<8>().0 {
                let value = u64::from_le_bytes(*word);
                nonzero |= value;
                hash = (hash ^ value).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            }
            Write::bytes(self, &bytes)?;
        }
        let tag = if nonzero == 0 {
            0
        } else {
            self.identify(at, hash ^ (hash >> 32))?
        };
        self.cursor = header;
        Write::u32(self, tag)?;
        if tag & LITERAL != 0 {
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
        if tag == 0 {
            const ZERO: [u8; 512] = [0; 512];
            for offset in (0..PAGE_BYTES).step_by(ZERO.len()) {
                if !write(offset, &ZERO) {
                    return Err(status::BAD_BUFFER);
                }
            }
            return Ok(());
        }
        let slot = (tag & !LITERAL).checked_sub(1).ok_or(status::BAD_BUFFER)?;
        let saved = self
            .offsets
            .get_mut(0)
            .and_then(|offsets| offsets.0.get_mut(slot as usize))
            .ok_or(status::BAD_BUFFER)?;
        if tag & LITERAL != 0 {
            *saved = self.cursor;
            self.cursor = self
                .cursor
                .checked_add(PAGE_BYTES as u64)
                .ok_or(status::BAD_BUFFER)?;
        } else if *saved == 0 {
            return Err(status::BAD_BUFFER);
        }
        let at = *saved;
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
