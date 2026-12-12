use super::*;
use crate::{STATUS_NULL_COUNT, STATUS_OUTPUT, mode0_running_count};

#[test]
fn the_watchdog_distinguishes_disagreement_from_delay() {
    let expected_pit_ticks = (CRYSTAL_HZ / 50) as u16;
    let tsc_hz = 3_200_000_000;
    let tsc_ticks = tsc_hz / 50;

    assert_eq!(
        watchdog_verdict(
            0,
            Some(tsc_ticks),
            Interval::Measured(expected_pit_ticks),
            expected_pit_ticks,
            tsc_hz,
        ),
        WatchdogVerdict::Stable
    );
    assert_eq!(
        watchdog_verdict(
            0,
            Some(0),
            Interval::Measured(expected_pit_ticks),
            expected_pit_ticks,
            tsc_hz,
        ),
        WatchdogVerdict::Disagreed,
        "a stopped TSC must be revoked"
    );
    assert_eq!(
        watchdog_verdict(
            0,
            Some(tsc_ticks / 2),
            Interval::Measured(expected_pit_ticks / 2),
            expected_pit_ticks,
            tsc_hz,
        ),
        WatchdogVerdict::Disagreed,
        "an early APIC expiry must be revoked"
    );
    assert_eq!(
        watchdog_verdict(
            0,
            Some(tsc_ticks * 2),
            Interval::Measured(expected_pit_ticks + expected_pit_ticks / 16),
            expected_pit_ticks,
            tsc_hz,
        ),
        WatchdogVerdict::Inconclusive,
        "a late handler must not accuse the clocks"
    );
    assert_eq!(
        watchdog_verdict(1, None, Interval::Measured(1), expected_pit_ticks, tsc_hz),
        WatchdogVerdict::Inconclusive,
        "a pending older interrupt does not belong to the newly armed timer"
    );
    assert_eq!(
        watchdog_verdict(0, Some(0), Interval::Measured(100), 60_000, tsc_hz),
        WatchdogVerdict::Inconclusive,
        "a window whose late bound passes the 16-bit span can have folded"
    );
}

#[test]
fn an_expired_interval_only_bounds_private_time() {
    let start = mode0_running_count(0, 60_000).ok();
    let counted = Interval::from_counts(start, mode0_running_count(0, 40_000));
    assert_eq!(counted, Interval::Measured(20_000));
    let terminal = Interval::from_counts(start, mode0_running_count(STATUS_OUTPUT, 40_000));
    assert_eq!(terminal.lower_bound(), 60_000);
    let tsc_hz = 1_000 * u64::from(CRYSTAL_HZ);
    assert_eq!(
        watchdog_verdict(0, Some(20_000_000), terminal, 20_000, tsc_hz),
        WatchdogVerdict::Inconclusive,
        "matching rates across a wrapped PIT value are not evidence"
    );
    assert_eq!(
        watchdog_verdict(0, None, terminal, 20_000, tsc_hz),
        WatchdogVerdict::Disagreed,
        "a reversed TSC is conclusive at a genuine expiry"
    );
    let unloaded = mode0_running_count(STATUS_OUTPUT | STATUS_NULL_COUNT, 0);
    assert_eq!(Interval::from_counts(start, unloaded).lower_bound(), 0);
    let unloaded_start = unloaded.ok();
    assert_eq!(
        Interval::from_counts(unloaded_start, mode0_running_count(STATUS_OUTPUT, 11_000))
            .lower_bound(),
        0
    );
    assert_eq!(
        Interval::from_counts(start, mode0_running_count(0, 60_001)),
        Interval::Invalid
    );
    assert_eq!(measured_hz(200_000, 20_000), 10 * u64::from(CRYSTAL_HZ));
}
