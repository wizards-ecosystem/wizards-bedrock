use core::sync::atomic::{AtomicU64, Ordering};

use world_tree::{Admission, NodeRef};
use wost::arch::current::percpu;

use super::Entry;
use crate::processors::MAX_PROCESSORS;

const EMPTY: u64 = u64::MAX;

#[repr(align(64))]
struct Slot(AtomicU64);

static SLOTS: [Slot; MAX_PROCESSORS] = [const { Slot(AtomicU64::new(EMPTY)) }; MAX_PROCESSORS];

fn tag(node: NodeRef) -> u64 {
    u64::from(node.node) << u32::BITS | u64::from(node.generation)
}

pub(super) fn count(node: NodeRef) -> u64 {
    let name = tag(node);
    SLOTS
        .iter()
        .filter(|slot| slot.0.load(Ordering::SeqCst) == name)
        .count() as u64
}

pub(super) struct Registration(&'static AtomicU64);

impl Registration {
    // The caller holds PinGuard, so its processor cannot migrate or publish another pin.
    pub(super) fn take(entry: &'static Entry, node: NodeRef, admission: Admission) -> Option<Self> {
        if !entry.state().admits(admission) {
            return None;
        }
        let slot = &SLOTS[percpu::processor()].0;
        slot.store(tag(node), Ordering::SeqCst);
        let published = Self(slot);
        (entry.state().admits(admission) && entry.is(node)).then_some(published)
    }
}

impl Drop for Registration {
    fn drop(&mut self) {
        self.0.store(EMPTY, Ordering::SeqCst);
    }
}
