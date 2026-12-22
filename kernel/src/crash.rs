use alloc::vec::Vec;
use core::panic::PanicInfo;
use core::sync::atomic::{AtomicU64, Ordering};

use boot_record::{Record, RecoveredPanic};
use panic_record::{Stored, store};
use wost::mm::crash_log;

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
    if let Some(Stored { sequence, text }) = Stored::read(region.bytes()) {
        info!(
            "{}",
            Record::RecoveredPanic(RecoveredPanic {
                sequence,
                bytes: text.len(),
            })
        );
        warn!("crash-log: {text}");
        object = object_of(text);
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

fn object_of(text: &str) -> Option<Vec<u8>> {
    let mut object = Vec::new();
    object
        .try_reserve_exact(native_abi::crash_log::TEXT_AT + text.len())
        .ok()?;
    object.extend_from_slice(&(text.len() as u64).to_le_bytes());
    object.extend_from_slice(text.as_bytes());
    Some(object)
}

// Runs in the panic reporter: no lock, no allocation, no device.
pub(crate) fn record(thread: &str, info: &PanicInfo<'_>) {
    let sequence = SEQUENCE.load(Ordering::Acquire);
    if sequence == 0 {
        return;
    }
    if let Some(mut region) = crash_log::take()
        && store(region.bytes_mut(), sequence, thread, info)
    {
        region.commit();
    }
}

#[cfg(feature = "crash-probe")]
pub(crate) fn probe(context: &mut crate::thread::ThreadContext) -> ! {
    while !crate::user::has_called() {
        crate::thread::sleep_ms(context, 10);
    }
    panic!("crash-probe: ring 3 is up");
}
