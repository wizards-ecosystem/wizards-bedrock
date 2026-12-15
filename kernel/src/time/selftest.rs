use core::sync::atomic::Ordering;

use timebase::Timebase;
use wost::arch::current::cpu;

use super::{ORIGIN, TSC_TO_NANOSECONDS};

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
