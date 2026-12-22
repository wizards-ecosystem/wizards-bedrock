use bedrock_sha256::Hasher;
use native_abi::PAGE_BYTES;
use native_abi::ring::status;
use native_abi::snapshot::{DIGEST_BYTES, Header, Page, Processor};
use wost::arch::current::{cpu, xstate};
use wost::mm::pool;

use super::super::World;
use super::super::archive::{Read, Write, hasher};
use super::super::current_is_dying;
use super::Image;
use crate::memory::{COPY_CHUNK, MemoryObject};
use crate::thread::ThreadContext;

// The snapshot an increment leaves pages out of, at the process whose pages come next.
struct Base<'a> {
    owner: &'a World,
    image: Option<&'a Image>,
    process: u32,
}

impl Base<'_> {
    // Reads the base's page at the address this one is mapped at; `false` if it has none.
    fn read(&self, place: Option<u64>, mut into: impl FnMut(usize, &[u8]) -> bool) -> bool {
        let source = self.image.zip(place).and_then(|(image, address)| {
            let process = image.processes.get(self.process).ok()?;
            process.sealed_page(self.owner, address).ok()
        });
        let Some((object, at)) = source else {
            return false;
        };
        let mut chunk = [0; COPY_CHUNK];
        (0..PAGE_BYTES)
            .step_by(COPY_CHUNK)
            .all(|offset| object.read(at + offset as u64, &mut chunk) && into(offset, &chunk))
    }
}

pub(super) enum Refusal {
    Status(u32),
    // The length of the whole stream.
    TooSmall(u64),
}

impl From<u32> for Refusal {
    fn from(code: u32) -> Self {
        Self::Status(code)
    }
}

struct Export<'a> {
    base: Base<'a>,
    into: &'a MemoryObject,
    hash: Hasher,
    // Goes on past the end of `into`, where nothing more is written.
    bytes: u64,
}

fn processor() -> Processor {
    Processor {
        colours: pool::colours(),
        components: xstate::extended_control(),
        features: cpu::features(),
    }
}

impl Image {
    pub(super) fn export(
        &self,
        owner: &World,
        base: Option<&Self>,
        into: &MemoryObject,
    ) -> Result<u64, Refusal> {
        let header = Header {
            base: base.map(|base| base.identity),
            identity: self.identity,
            processor: processor(),
        };
        let mut out = Export {
            base: Base {
                owner,
                image: base,
                process: 0,
            },
            into,
            hash: hasher(),
            bytes: 0,
        };
        out.bytes(&header.encode())?;
        self.save(&mut out)?;
        let digest = out.hash.finish();
        let length = out
            .bytes
            .checked_add(DIGEST_BYTES as u64)
            .ok_or(status::LIMIT)?;
        if into.write(out.bytes, &digest) {
            Ok(length)
        } else {
            Err(Refusal::TooSmall(length))
        }
    }

    // `end` is the length of the stream at the start of `from`. Nothing is kept unless all of it was
    // read and its digest is the one of the bytes that were read.
    pub(super) fn import(
        context: &mut ThreadContext,
        owner: &World,
        base: Option<&Self>,
        from: &MemoryObject,
        end: u64,
    ) -> Result<Self, u32> {
        let end = end
            .checked_sub(DIGEST_BYTES as u64)
            .filter(|_| end <= from.bytes())
            .ok_or(status::BAD_BUFFER)?;
        let mut input = Import {
            base: Base {
                owner,
                image: base,
                process: 0,
            },
            from,
            hash: hasher(),
            end,
        };
        let mut header = [0; Header::BYTES];
        input.bytes(&mut header)?;
        let header = Header::decode(&header).ok_or(status::BAD_BUFFER)?;
        if header.base != base.map(|base| base.identity) {
            return Err(status::DENIED);
        }
        if header.processor != processor() {
            return Err(status::UNAVAILABLE);
        }
        let image = Self::load(context, owner, &mut input, header.identity)?;
        let mut digest = [0; DIGEST_BYTES];
        if input.hash.bytes() != end
            || !from.read(end, &mut digest)
            || input.hash.finish() != digest
        {
            return Err(status::BAD_BUFFER);
        }
        Ok(image)
    }
}

impl Write for Export<'_> {
    fn bytes(&mut self, data: &[u8]) -> Result<(), u32> {
        if self.into.write(self.bytes, data) {
            self.hash.update(data).map_err(|_| status::LIMIT)?;
        }
        self.bytes = self
            .bytes
            .checked_add(data.len() as u64)
            .ok_or(status::LIMIT)?;
        Ok(())
    }

    fn page(
        &mut self,
        place: Option<u64>,
        mut read: impl FnMut(usize, &mut [u8]) -> bool,
    ) -> Result<(), u32> {
        if current_is_dying() {
            return Err(status::CANCELLED);
        }
        let mut chunk = [0; COPY_CHUNK];
        let offsets = || (0..PAGE_BYTES).step_by(COPY_CHUNK);
        if offsets().all(|at| read(at, &mut chunk) && chunk.iter().all(|&byte| byte == 0)) {
            return self.u8(Page::Zero as u8);
        }
        if self
            .base
            .read(place, |at, saved| read(at, &mut chunk) && chunk == *saved)
        {
            return self.u8(Page::Base as u8);
        }
        self.u8(Page::Literal as u8)?;
        for at in offsets() {
            if !read(at, &mut chunk) {
                return Err(status::BAD_BUFFER);
            }
            self.bytes(&chunk)?;
        }
        Ok(())
    }

    fn process(&mut self, index: u32) {
        self.base.process = index;
    }
}

// The stream's memory can change while it is read, so every value is copied once and only the copy is
// hashed and used.
struct Import<'a> {
    base: Base<'a>,
    from: &'a MemoryObject,
    // Counts the bytes that were read.
    hash: Hasher,
    end: u64,
}

impl Read for Import<'_> {
    fn bytes(&mut self, data: &mut [u8]) -> Result<(), u32> {
        let at = self.hash.bytes();
        if self.end - at < data.len() as u64 || !self.from.read(at, data) {
            return Err(status::BAD_BUFFER);
        }
        self.hash.update(data).map_err(|_| status::LIMIT)
    }

    fn page_into_zeroed(
        &mut self,
        place: Option<u64>,
        frame: &mut pool::ArenaFrame,
    ) -> Result<(), u32> {
        if current_is_dying() {
            return Err(status::CANCELLED);
        }
        match Page::from_tag(self.u8()?).ok_or(status::BAD_BUFFER)? {
            Page::Zero => {}
            Page::Literal => {
                let mut chunk = [0; COPY_CHUNK];
                for at in (0..PAGE_BYTES).step_by(COPY_CHUNK) {
                    self.bytes(&mut chunk)?;
                    if !frame.write_at(at, &chunk) {
                        return Err(status::BAD_BUFFER);
                    }
                }
            }
            Page::Base => {
                if !self.base.read(place, |at, saved| frame.write_at(at, saved)) {
                    return Err(status::BAD_BUFFER);
                }
            }
        }
        Ok(())
    }

    fn process(&mut self, index: u32) {
        self.base.process = index;
    }
}
