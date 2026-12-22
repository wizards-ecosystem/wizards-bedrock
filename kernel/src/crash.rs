use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use boot_record::{Record, RecoveredPanic};
use panic_record::{Stored, store};
use wost::mm::crash_log;

use crate::trace::{Newest, SEPARATOR};
use crate::{info, warn};

// The sequence number of a panic in this boot. Zero until the previous record has been read, so
// an earlier panic leaves that record alone.
static SEQUENCE: AtomicU64 = AtomicU64::new(0);

// The recovered text as the `CRASH_LOG` object holds it.
pub(crate) fn recover() -> Option<Vec<u8>> {
    let Some(mut region) = crash_log::take() else {
        warn!(
            "crash-log: no memory holds one; a panic reaches only the serial line and the screen"
        );
        return None;
    };
    let mut object = None;
    let mut previous = 0;
    let (panic, trace) = region.bytes().split_at(region.bytes().len() / 2);
    if let Some(Stored { sequence, text }) = Stored::read(panic) {
        let trace = Stored::read(trace)
            .filter(|trace| trace.sequence == sequence)
            .map_or("", |trace| trace.text);
        info!(
            "{}",
            Record::RecoveredPanic(RecoveredPanic {
                sequence,
                bytes: text.len(),
            })
        );
        warn!("crash-log: {text}");
        for record in trace.split_terminator(SEPARATOR) {
            warn!("crash-log: {record}");
        }
        object = object_of(text, trace);
        if object.is_none() {
            warn!("crash-log: no memory to hand the text to ring 3");
        }
        previous = sequence;
    }
    region.bytes_mut().fill(0);
    region.commit();
    SEQUENCE.store(previous.saturating_add(1), Ordering::Release);
    object
}

// The panic, then each trace record, one to a line.
fn object_of(text: &str, trace: &str) -> Option<Vec<u8>> {
    let lines = || core::iter::once(text).chain(trace.split_terminator(SEPARATOR));
    let length = lines().map(|line| line.len() + 1).sum::<usize>() - 1;
    let mut object = Vec::new();
    object
        .try_reserve_exact(native_abi::crash_log::TEXT_AT + length)
        .ok()?;
    object.extend_from_slice(&(length as u64).to_le_bytes());
    for (index, line) in lines().enumerate() {
        if index != 0 {
            object.push(b'\n');
        }
        object.extend_from_slice(line.as_bytes());
    }
    Some(object)
}

// Runs in the panic reporter: no lock, no allocation, no device. The panic is complete in memory
// before the trace is touched, so a fault while storing the trace loses only the trace.
pub(crate) fn record(thread: &str, info: &PanicInfo<'_>) {
    let sequence = SEQUENCE.load(Ordering::Acquire);
    if sequence == 0 {
        return;
    }
    if let Some(mut region) = crash_log::take() {
        let half = region.bytes().len() / 2;
        let stored = store(
            &mut region.bytes_mut()[..half],
            sequence,
            format_args!("thread '{thread}': {info}"),
        );
        region.commit();
        if !stored {
            return;
        }
    }
    if let Some(mut region) = crash_log::take() {
        let half = region.bytes().len() / 2;
        if store(&mut region.bytes_mut()[half..], sequence, Newest) {
            region.commit();
        }
    }
}

#[cfg(feature = "crash-probe")]
pub(crate) fn probe(context: &mut crate::thread::ThreadContext) -> ! {
    while !crate::user::has_called() {
        crate::thread::sleep_ms(context, 10);
    }
    panic!("crash-probe: ring 3 is up");
}
