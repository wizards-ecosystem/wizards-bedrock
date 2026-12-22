use core::fmt;

use native_abi::limits::TRACE_RINGS;
use trace_ring::{Batch, NOBODY, Record, Ring, TIME, WORDS, Words};
use world_tree::NodeRef;
use wost::arch::current::{cpu, interrupt, percpu};

use crate::processors::MAX_PROCESSORS;
use crate::thread::{self, ThreadRef};
use crate::time;

pub(crate) use trace_ring::Kind;

const RECORDS: usize = 1024;

// The newest records of each processor that a panic keeps.
const KEPT: usize = 8;

const _: () = assert!(
    MAX_PROCESSORS == TRACE_RINGS as usize,
    "a reader asks for one ring per processor"
);

static RINGS: [Ring<RECORDS>; MAX_PROCESSORS] = [const { Ring::new() }; MAX_PROCESSORS];

pub(crate) fn record(kind: Kind, first: u64, second: u64) {
    let excluded = interrupt::disable();
    record_as(thread::current(), kind, first, second);
    excluded.restore();
}

// The caller has interrupts off, so neither a switch nor an interrupt comes between choosing the
// ring and ending the record. No exception handler records either, so a ring has one writer.
pub(crate) fn record_as(thread: Option<ThreadRef>, kind: Kind, first: u64, second: u64) {
    let (world, thread) = thread.map_or(NOBODY, |thread| {
        (
            thread.world().node as u16,
            (thread.id() >> u32::BITS) as u32,
        )
    });
    let processor = percpu::processor();
    RINGS[processor].push(Record {
        kind,
        processor: processor as u8,
        world,
        thread,
        time: cpu::timestamp(),
        first,
        second,
    });
}

// A thread or process by its world's node and its place in that world's pool.
pub(crate) fn named(world: NodeRef, place: u64) -> u64 {
    u64::from(world.node) << u32::BITS | place >> u32::BITS
}

// The position after the newest record of a processor's ring.
pub(crate) fn end(processor: u64) -> Option<u64> {
    ring(processor).map(Ring::end)
}

pub(crate) fn read(processor: u64, from: u64, out: &mut [Words]) -> Option<Batch> {
    let batch = ring(processor)?.read(from, out);
    for words in &mut out[..batch.records] {
        words[TIME] = time::counter_ns(words[TIME]);
    }
    Some(batch)
}

fn ring(processor: u64) -> Option<&'static Ring<RECORDS>> {
    RINGS.get(usize::try_from(processor).ok()?)
}

// Every processor's newest records, for the panic reporter: it only loads and computes, so it is
// safe whatever the stopped processors were doing.
#[derive(Debug)]
pub(crate) struct Newest;

pub(crate) const SEPARATOR: &str = "; ";

impl fmt::Display for Newest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut separator = "";
        for processor in 0..MAX_PROCESSORS as u64 {
            let mut words = [[0; WORDS]; KEPT];
            let from = end(processor).unwrap_or(0).saturating_sub(KEPT as u64);
            let Some(batch) = read(processor, from, &mut words) else {
                continue;
            };
            for record in words[..batch.records]
                .iter()
                .copied()
                .filter_map(Record::from_words)
            {
                write!(formatter, "{separator}{record}")?;
                separator = SEPARATOR;
            }
        }
        Ok(())
    }
}
