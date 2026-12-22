#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

mod record;

use core::sync::atomic::{AtomicU64, Ordering, fence};

pub use record::{BYTES, Kind, NOBODY, Record, TIME, WORDS, Words};

#[derive(Debug)]
#[repr(align(64))]
struct Head {
    // Records whose write has begun, and records whose write has ended.
    begun: AtomicU64,
    ended: AtomicU64,
}

// The last `N` records of one writer. A position counts every record ever written and never wraps.
#[derive(Debug)]
pub struct Ring<const N: usize> {
    head: Head,
    slots: [[AtomicU64; WORDS]; N],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Batch {
    // How many records are at the start of the reader's array.
    pub records: usize,
    // The position after the last of them.
    pub next: u64,
    // Records between the asked position and `next` that were overwritten before they were read.
    pub lost: u64,
}

impl<const N: usize> Ring<N> {
    pub const fn new() -> Self {
        const {
            assert!(
                N.is_power_of_two(),
                "a ring holds a power of two of records"
            );
        };
        Self {
            head: Head {
                begun: AtomicU64::new(0),
                ended: AtomicU64::new(0),
            },
            slots: [const { [const { AtomicU64::new(0) }; WORDS] }; N],
        }
    }

    // One writer at a time: the caller keeps off whatever else could write here until it returns.
    pub fn push(&self, record: Record) {
        let position = self.head.ended.load(Ordering::Relaxed);
        self.head.begun.store(position + 1, Ordering::Relaxed);
        // A reader that sees any word below also sees the slot's old record as gone.
        fence(Ordering::Release);
        for (slot, word) in self.slot(position).iter().zip(record.to_words()) {
            slot.store(word, Ordering::Relaxed);
        }
        self.head.ended.store(position + 1, Ordering::Release);
    }

    pub fn end(&self) -> u64 {
        self.head.ended.load(Ordering::Acquire)
    }

    // The oldest records from `from` on that are still whole, while the writer goes on writing.
    pub fn read(&self, from: u64, out: &mut [Words]) -> Batch {
        let end = self.end();
        let first = from.max(end.saturating_sub(N as u64));
        let count = end.saturating_sub(first).min(out.len() as u64) as usize;
        for (position, words) in (first..).zip(&mut out[..count]) {
            for (word, slot) in words.iter_mut().zip(self.slot(position)) {
                *word = slot.load(Ordering::Relaxed);
            }
        }
        fence(Ordering::Acquire);
        let begun = self.head.begun.load(Ordering::Relaxed);
        let whole = begun.saturating_sub(N as u64);
        let torn = whole.saturating_sub(first).min(count as u64);
        out[..count].rotate_left(torn as usize);
        Batch {
            records: count - torn as usize,
            next: first + count as u64,
            lost: first - from + torn,
        }
    }

    const fn slot(&self, position: u64) -> &[AtomicU64; WORDS] {
        &self.slots[position as usize % N]
    }
}

impl<const N: usize> Default for Ring<N> {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests;
