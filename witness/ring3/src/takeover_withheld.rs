use net_core::stack::{FRAME_BYTES, Frame};

const SLOTS: usize = 64;

pub(super) const BYTES: usize = SLOTS * FRAME_BYTES;

#[derive(Clone, Copy)]
pub(super) struct Entry {
    pub(super) length: usize,
    pub(super) position: u64,
    pub(super) since: u64,
}

// The frames from the service's address in the order the world sent them, each with the end of the
// log when it was taken.
pub(super) struct Withheld {
    frames: &'static mut [Frame],
    entries: [Entry; SLOTS],
    first: usize,
    count: usize,
}

impl Withheld {
    pub(super) const fn over(bytes: &'static mut [u8; BYTES]) -> Self {
        Self {
            frames: bytes.as_chunks_mut().0,
            entries: [Entry {
                length: 0,
                position: 0,
                since: 0,
            }; SLOTS],
            first: 0,
            count: 0,
        }
    }

    // A frame that finds no room is lost as on a wire.
    pub(super) fn push(&mut self, frame: &Frame, entry: Entry) {
        if self.count == SLOTS || entry.length > FRAME_BYTES {
            return;
        }
        let slot = (self.first + self.count) % SLOTS;
        self.frames[slot][..entry.length].copy_from_slice(&frame[..entry.length]);
        self.entries[slot] = entry;
        self.count += 1;
    }

    pub(super) fn first(&self) -> Option<(&Frame, Entry)> {
        (self.count != 0).then(|| (&self.frames[self.first], self.entries[self.first]))
    }

    pub(super) const fn drop_first(&mut self) {
        if self.count != 0 {
            self.first = (self.first + 1) % SLOTS;
            self.count -= 1;
        }
    }

    pub(super) const fn clear(&mut self) {
        self.count = 0;
    }
}
