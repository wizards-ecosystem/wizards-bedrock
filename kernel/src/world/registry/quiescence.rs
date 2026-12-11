use core::sync::atomic::{AtomicU64, Ordering};

use world_tree::{Admission, NodeRef};
use wost::arch::current::percpu;
use wost::sync::{Leaf, SpinLock};

use super::Entry;
use crate::processors::MAX_PROCESSORS;

#[repr(align(64))]
struct CpuSequence(AtomicU64);

static SEQUENCES: [CpuSequence; MAX_PROCESSORS] =
    [const { CpuSequence(AtomicU64::new(0)) }; MAX_PROCESSORS];

#[derive(Debug)]
pub(super) struct GracePeriod(SpinLock<Leaf, Option<[u64; MAX_PROCESSORS]>>);

impl GracePeriod {
    pub(super) const fn new() -> Self {
        Self(SpinLock::new(None))
    }

    // Keep the first post-close observation so later pin traffic cannot extend the grace period.
    pub(super) fn pending(&self) -> u64 {
        let mut saved = self.0.lock_leaf();
        let snapshot = saved.get_or_insert_with(|| {
            core::array::from_fn(|cpu| SEQUENCES[cpu].0.load(Ordering::SeqCst))
        });
        snapshot
            .iter()
            .zip(&SEQUENCES)
            .filter(|&(seen, now)| seen & 1 != 0 && now.0.load(Ordering::SeqCst) == *seen)
            .count() as u64
    }

    pub(super) fn clear(&self) {
        *self.0.lock_leaf() = None;
    }
}

pub(super) struct Registration {
    sequence: &'static AtomicU64,
    end: u64,
}

impl Registration {
    // PinGuard keeps this processor as the sole writer until the registration drops.
    pub(super) fn take(entry: &'static Entry, node: NodeRef, admission: Admission) -> Option<Self> {
        if !entry.state().admits(admission) {
            return None;
        }
        let sequence = &SEQUENCES[percpu::processor()].0;
        let end = sequence.load(Ordering::Relaxed).checked_add(2)?;
        sequence.store(end - 1, Ordering::SeqCst);
        let entered = Self { sequence, end };
        (entry.state().admits(admission) && entry.is(node)).then_some(entered)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.sequence.store(self.end, Ordering::SeqCst);
    }
}
