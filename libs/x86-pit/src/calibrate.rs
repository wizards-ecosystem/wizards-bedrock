use crate::{CRYSTAL_HZ, CountRefusal};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Interval {
    Measured(u16),
    Terminal(u16),
    Invalid,
}

impl Interval {
    pub const fn from_counts(start: Option<u16>, end: Result<u16, CountRefusal>) -> Self {
        match (start, end) {
            (Some(start), Ok(end)) if end <= start => Self::Measured(start - end),
            (Some(start), Err(CountRefusal::Terminal)) => Self::Terminal(start),
            _ => Self::Invalid,
        }
    }

    pub const fn lower_bound(self) -> u16 {
        match self {
            Self::Measured(ticks) | Self::Terminal(ticks) => ticks,
            Self::Invalid => 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WatchdogVerdict {
    Stable,
    Inconclusive,
    Disagreed,
}

// A late expiry is inconclusive because latency and a slow APIC look alike.
pub const fn watchdog_verdict(
    apic_remaining: u32,
    tsc_ticks: Option<u64>,
    interval: Interval,
    expected_pit_ticks: u16,
    expected_tsc_hz: u64,
) -> WatchdogVerdict {
    const AGREEMENT_DIVISOR: u64 = 64;
    const LATE_TICKS: u64 = CRYSTAL_HZ as u64 / 100;

    if apic_remaining != 0 || expected_pit_ticks == 0 || expected_tsc_hz == 0 {
        return WatchdogVerdict::Inconclusive;
    }
    let Some(tsc_ticks) = tsc_ticks else {
        return WatchdogVerdict::Disagreed;
    };
    let Interval::Measured(pit_ticks) = interval else {
        return WatchdogVerdict::Inconclusive;
    };

    let expected = expected_pit_ticks as u64;
    let tolerance = expected / AGREEMENT_DIVISOR;
    let tolerance = if tolerance == 0 { 1 } else { tolerance };
    let pit_ticks = pit_ticks as u64;
    let latest_unambiguous = expected + LATE_TICKS;
    let maximum_tsc_ticks =
        expected_tsc_hz as u128 * latest_unambiguous as u128 / CRYSTAL_HZ as u128;
    if latest_unambiguous > u16::MAX as u64
        || tsc_ticks as u128 > maximum_tsc_ticks
        || pit_ticks > expected + tolerance
    {
        return WatchdogVerdict::Inconclusive;
    }
    if pit_ticks < expected.saturating_sub(tolerance) {
        return WatchdogVerdict::Disagreed;
    }

    let observed_hz = measured_hz(tsc_ticks, pit_ticks as u16);
    if observed_hz.abs_diff(expected_tsc_hz) <= expected_tsc_hz / AGREEMENT_DIVISOR {
        WatchdogVerdict::Stable
    } else {
        WatchdogVerdict::Disagreed
    }
}

// Zero for an empty window or an overflowing product; the caller applies a plausibility bound.
pub const fn measured_hz(counted: u64, pit_ticks: u16) -> u64 {
    if pit_ticks == 0 {
        return 0;
    }
    let denominator = pit_ticks as u64;
    match rounded_numerator(counted, denominator) {
        Some(numerator) => numerator / denominator,
        None => 0,
    }
}

const fn rounded_numerator(counted: u64, denominator: u64) -> Option<u64> {
    match counted.checked_mul(CRYSTAL_HZ as u64) {
        Some(product) => product.checked_add(denominator / 2),
        None => None,
    }
}

#[cfg(test)]
mod tests;
