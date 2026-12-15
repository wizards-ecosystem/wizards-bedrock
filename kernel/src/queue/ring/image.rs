use core::ops::Range;

use native_abi::ring::{BYTES, COMPLETIONS, DATA_BYTES, SUBMISSIONS, VERSION, header, status};
use ring_proto::{Capacity, Drained};
use wost::mm::pool::{self, ArenaFrame, Earmark, FrameKind};

use super::{load_index, publish_index};
use crate::queue::{PUBLICATION_WORDS, Queue, SharedQueue};
use crate::thread::ThreadContext;
use crate::world::World;
use crate::world::archive::{Read, Write};

const INDICES: [usize; PUBLICATION_WORDS] = [
    header::SUBMISSION_HEAD,
    header::SUBMISSION_TAIL,
    header::COMPLETION_HEAD,
    header::COMPLETION_TAIL,
];
const PAYLOAD: [Range<usize>; 2] = [
    0..header::SUBMISSION_HEAD,
    header::COMPLETION_TAIL + size_of::<u32>()..BYTES,
];

#[derive(Debug)]
pub(crate) struct RingImage {
    pages: ArenaFrame,
    data: ArenaFrame,
    protocol: Drained,
}

impl SharedQueue {
    fn drained_protocol(&self) -> Option<Drained> {
        self.protocol
            .capture(INDICES.map(|at| load_index(&self.pages, at)))
    }
}

impl Queue {
    fn idle_without_buffers(&self) -> bool {
        self.is_quiet() && self.buffers.lock_leaf().iter().all(Option::is_none)
    }

    pub(crate) fn drained(&self) -> bool {
        self.idle_without_buffers() && self.ring.lock_leaf().drained_protocol().is_some()
    }

    pub(crate) fn capture(
        &self,
        context: &mut ThreadContext,
        owner: &World,
    ) -> Result<RingImage, u32> {
        if !self.idle_without_buffers() {
            return Err(status::BUSY);
        }
        let mut earmark =
            pool::earmark(context, owner.arena(), 2).map_err(|_| status::NO_MEMORY)?;
        let mut pages = earmark
            .take(FrameKind::ArenaData)
            .ok_or(status::NO_MEMORY)?;
        let mut data = earmark
            .take(FrameKind::ArenaData)
            .ok_or(status::NO_MEMORY)?;
        let protocol = {
            let ring = self.ring.lock_leaf();
            let protocol = ring.drained_protocol().ok_or(status::BUSY)?;
            for range in PAYLOAD {
                copy(
                    range,
                    |at, bytes| ring.pages.read_payload_at(at, bytes),
                    |at, bytes| pages.write_at(at, bytes),
                )?;
            }
            copy(
                0..DATA_BYTES,
                |at, bytes| ring.data.read_at(at, bytes),
                |at, bytes| data.write_at(at, bytes),
            )?;
            protocol
        };
        RingImage::validated(pages, data, protocol)
    }
}

impl RingImage {
    fn validated(pages: ArenaFrame, data: ArenaFrame, protocol: Drained) -> Result<Self, u32> {
        for (at, expected) in [
            (header::VERSION, VERSION),
            (header::SUBMISSIONS, SUBMISSIONS),
            (header::COMPLETIONS, COMPLETIONS),
        ] {
            let mut word = [0; size_of::<u32>()];
            if !pages.read_at(at, &mut word) || u32::from_le_bytes(word) != expected {
                return Err(status::BAD_BUFFER);
            }
        }
        Ok(Self {
            pages,
            data,
            protocol,
        })
    }

    pub(crate) fn save(&self, out: &mut impl Write) -> Result<(), u32> {
        out.u32(self.protocol.cursor())?;
        for frame in [&self.pages, &self.data] {
            out.page(|at, bytes| frame.read_at(at, bytes))?;
        }
        Ok(())
    }

    pub(crate) fn load(
        context: &mut ThreadContext,
        owner: &World,
        input: &mut impl Read,
    ) -> Result<Self, u32> {
        let protocol = Drained::new(
            Capacity::new(SUBMISSIONS).map_err(|_| status::LIMIT)?,
            Capacity::new(COMPLETIONS).map_err(|_| status::LIMIT)?,
            input.u32()?,
        )
        .map_err(|_| status::BAD_BUFFER)?;
        let mut earmark =
            pool::earmark(context, owner.arena(), 2).map_err(|_| status::NO_MEMORY)?;
        let mut read = || {
            let mut frame = earmark
                .take(FrameKind::ArenaData)
                .ok_or(status::NO_MEMORY)?;
            input.page(|at, bytes| frame.write_at(at, bytes))?;
            Ok::<_, u32>(frame)
        };
        Self::validated(read()?, read()?, protocol)
    }

    pub(crate) fn restore(&self, earmark: &mut Earmark, rekey: u64) -> Result<SharedQueue, u32> {
        let mut ring = SharedQueue::new(earmark).ok_or(status::NO_MEMORY)?;
        for range in PAYLOAD {
            copy(
                range,
                |at, bytes| self.pages.read_at(at, bytes),
                |at, bytes| ring.pages.write_payload_at(at, bytes),
            )?;
        }
        copy(
            0..DATA_BYTES,
            |at, bytes| self.data.read_at(at, bytes),
            |at, bytes| ring.data.write_at(at, bytes),
        )?;
        if !ring
            .pages
            .write_payload_at(header::REKEY, &rekey.to_le_bytes())
        {
            return Err(status::BAD_BUFFER);
        }
        let (protocol, words) = self.protocol.restore();
        ring.protocol = protocol;
        for (at, value) in INDICES.into_iter().zip(words) {
            publish_index(&ring.pages, at, value);
        }
        Ok(ring)
    }
}

fn copy(
    range: Range<usize>,
    mut read: impl FnMut(usize, &mut [u8]) -> bool,
    mut write: impl FnMut(usize, &[u8]) -> bool,
) -> Result<(), u32> {
    let mut bytes = [0; 256];
    let mut at = range.start;
    while at < range.end {
        let len = bytes.len().min(range.end - at);
        if !read(at, &mut bytes[..len]) || !write(at, &bytes[..len]) {
            return Err(status::BAD_BUFFER);
        }
        at += len;
    }
    Ok(())
}
