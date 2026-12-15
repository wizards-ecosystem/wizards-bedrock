use bedrock_sha256::Hasher;
use image_store::Error;
use native_abi::ring::status;
use wost::mm::pool;
use wost::mm::slab::Blank;

use super::World;
use crate::arena::Pages;
use crate::thread::ThreadContext;

pub(crate) trait Write {
    fn bytes(&mut self, data: &[u8]) -> Result<(), u32>;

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
}

const CHUNK: usize = 3968;

struct Chunk([u8; CHUNK]);

impl Blank for Chunk {
    const BLANK: Self = Self([0; CHUNK]);
}

pub(super) struct Archive {
    pages: Pages<Chunk>,
    bytes: u64,
    cursor: u64,
}

impl Archive {
    pub(super) fn new(context: &mut ThreadContext, owner: &World, size: Size) -> Result<Self, u32> {
        let count = u32::try_from(size.0.div_ceil(CHUNK as u64)).map_err(|_| status::LIMIT)?;
        let frames = Pages::<Chunk>::frames_for(count);
        let mut earmark =
            pool::earmark(context, owner.arena(), frames).map_err(|_| status::NO_MEMORY)?;
        Ok(Self {
            pages: Pages::build(&mut earmark, count),
            bytes: size.0,
            cursor: 0,
        })
    }

    fn span(&mut self, at: u64, len: usize) -> Result<&mut [u8], u32> {
        if at > self.bytes || self.bytes - at < len as u64 {
            return Err(status::BAD_BUFFER);
        }
        let page = u32::try_from(at / CHUNK as u64).map_err(|_| status::LIMIT)?;
        let start = (at % CHUNK as u64) as usize;
        let chunk = self.pages.get_mut(page).ok_or(status::BAD_BUFFER)?;
        Ok(&mut chunk.0[start..][..len.min(CHUNK - start)])
    }

    pub(super) fn finished(&self) -> Result<(), u32> {
        if self.cursor != self.bytes {
            return Err(status::BAD_BUFFER);
        }
        Ok(())
    }

    fn digest(&mut self) -> Result<[u8; 32], u32> {
        let mut hash = Hasher::new();
        while hash.bytes() < self.bytes {
            let len = (self.bytes - hash.bytes()).min(CHUNK as u64);
            let bytes = self.span(hash.bytes(), len as usize)?;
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
        if archive.digest()? != receipt.digest {
            return Err(status::IO);
        }
        archive.cursor = 0;
        Ok(archive)
    }
}

impl Write for Archive {
    fn bytes(&mut self, mut data: &[u8]) -> Result<(), u32> {
        while !data.is_empty() {
            let into = self.span(self.cursor, data.len())?;
            let n = into.len();
            into.copy_from_slice(&data[..n]);
            data = &data[n..];
            self.cursor += n as u64;
        }
        Ok(())
    }
}

impl Read for Archive {
    fn bytes(&mut self, mut data: &mut [u8]) -> Result<(), u32> {
        while !data.is_empty() {
            let from = self.span(self.cursor, data.len())?;
            let n = from.len();
            data[..n].copy_from_slice(from);
            data = &mut data[n..];
            self.cursor += n as u64;
        }
        Ok(())
    }
}
