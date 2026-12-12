use core::sync::atomic::{AtomicU64, Ordering};

use timebase::Timebase;
use wost::arch::current::cpu;

use super::{ORIGIN, TSC_TO_NANOSECONDS};

pub(super) static EXPIRIES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn adjacent_readings_for_test() -> (u64, u64) {
    let elapsed = Timebase::from_bits(TSC_TO_NANOSECONDS.load(Ordering::Acquire));
    let first = cpu::timestamp();
    let second = cpu::timestamp();
    let origin = ORIGIN.load(Ordering::Relaxed);
    (
        elapsed.elapsed(origin, first),
        elapsed.elapsed(origin, second),
    )
}

pub(crate) fn expiries() -> u64 {
    EXPIRIES.load(Ordering::Relaxed)
}
