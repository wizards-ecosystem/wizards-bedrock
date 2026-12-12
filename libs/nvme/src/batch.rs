use crate::{Capacity, Completion};

pub const READ_BATCH: usize = 32;

#[derive(Debug)]
pub struct ReadBatch {
    capacity: Capacity,
    first_slot: u32,
    consumed: u32,
    first_id: u16,
    queue: u16,
    pending: u32,
}

impl ReadBatch {
    pub const fn new(
        capacity: Capacity,
        first_slot: u32,
        first_id: u16,
        queue: u16,
    ) -> Option<Self> {
        if capacity.entries() <= READ_BATCH as u32 || first_slot >= capacity.entries() || queue == 0
        {
            return None;
        }
        Some(Self {
            capacity,
            first_slot,
            consumed: 0,
            first_id,
            queue,
            pending: u32::MAX,
        })
    }

    pub const fn tail(&self) -> u32 {
        (self.first_slot + READ_BATCH as u32) % self.capacity.entries()
    }

    #[must_use = "a refused completion does not establish DMA quiescence"]
    pub fn accept(&mut self, entry: Completion) -> bool {
        let index = u32::from(entry.id.wrapping_sub(self.first_id));
        let Some(bit) = 1_u32.checked_shl(index) else {
            return false;
        };
        let head = u32::from(entry.submission_head);
        let entries = self.capacity.entries();
        let consumed = (head + entries - self.first_slot) % entries;
        if entry.submission_queue != self.queue
            || self.pending & bit == 0
            || head >= entries
            || consumed <= index
            || consumed < self.consumed
            || consumed > READ_BATCH as u32
        {
            return false;
        }
        self.pending &= !bit;
        self.consumed = consumed;
        true
    }

    pub const fn complete(&self) -> bool {
        self.pending == 0
    }
}
