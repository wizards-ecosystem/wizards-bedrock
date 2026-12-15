use core::ops::Range;

use native_abi::ring::{BYTES, COMPLETIONS, DATA_BYTES, SUBMISSIONS, VERSION, header, status};
use ring_proto::Queues;
use wost::mm::pool::{self, ArenaFrame, Earmark, FrameKind};

use super::{load_index, publish_index};
use crate::queue::{PUBLICATION_WORDS, Queue, SharedQueue};
use crate::thread::ThreadContext;
use crate::world::World;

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
    protocol: Queues,
}

impl SharedQueue {
    fn drained_protocol(&self) -> Option<Queues> {
        let mut protocol = self.protocol;
        let cursor = protocol.submissions().head();
        if !protocol.is_consistent()
            || protocol.outstanding() != 0
            || !protocol.submissions().is_empty()
            || protocol.completions().tail() != cursor
            || INDICES
                .iter()
                .any(|&at| load_index(&self.pages, at) != cursor)
        {
            return None;
        }
        protocol.reap_up_to(cursor);
        protocol.completions().is_empty().then_some(protocol)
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
        Ok(RingImage {
            pages,
            data,
            protocol,
        })
    }
}

impl RingImage {
    pub(crate) fn restore(&self, earmark: &mut Earmark) -> Result<SharedQueue, u32> {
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
        ring.protocol = self.protocol;
        for at in INDICES {
            publish_index(&ring.pages, at, self.protocol.submissions().head());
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
