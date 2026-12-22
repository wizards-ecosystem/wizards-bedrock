use core::sync::atomic::{AtomicU64, Ordering};

use world_tree::NodeRef;
use wost::arch::current::percpu;
use wost::mm::pool;

use crate::processors::MAX_PROCESSORS;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Count {
    Calls,
    Faults,
    Interrupts,
    Operations,
    MessagesSent,
    MessagesReceived,
    BytesSent,
    BytesReceived,
}

const COUNTS: usize = Count::BytesReceived as usize + 1;

const CAPACITY: usize = pool::capacity() as usize;

#[repr(align(64))]
struct Line([AtomicU64; COUNTS]);

const _: () = assert!(size_of::<Line>() == 64, "a world's counts leave their line");

// By processor first, so no two processors write neighbouring lines.
static LINES: [[Line; CAPACITY]; MAX_PROCESSORS] =
    [const { [const { Line([const { AtomicU64::new(0) }; COUNTS]) }; CAPACITY] }; MAX_PROCESSORS];

// The caller keeps the world from being reclaimed: it runs in it, holds it or pins it. The add is
// atomic because a thread can move to another processor between choosing the line and adding.
pub(crate) fn add(world: NodeRef, count: Count, amount: u64) {
    LINES[percpu::processor()][world.node as usize].0[count as usize]
        .fetch_add(amount, Ordering::Relaxed);
}

// Before the message can be read, so whoever has read it finds it counted.
pub(crate) fn sent(world: NodeRef, bytes: usize) {
    add(world, Count::MessagesSent, 1);
    add(world, Count::BytesSent, bytes as u64);
}

pub(crate) fn received(world: NodeRef, bytes: usize) {
    add(world, Count::MessagesReceived, 1);
    add(world, Count::BytesReceived, bytes as u64);
}

pub(super) fn total(world: NodeRef, count: Count) -> u64 {
    LINES
        .iter()
        .map(|lines| lines[world.node as usize].0[count as usize].load(Ordering::Relaxed))
        .fold(0, u64::wrapping_add)
}

// While the node is free, so no thread or pin of either generation counts here.
pub(super) fn reset(node: u32) {
    for count in LINES.iter().flat_map(|lines| &lines[node as usize].0) {
        count.store(0, Ordering::Relaxed);
    }
}
