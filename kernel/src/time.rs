use core::fmt;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use timebase::{Clock, Timebase};
use wost::arch::current::{apic, cpu, interrupt, percpu};
use wost::sync::{Leaf, SpinLock};
use x86_apic::timer::{self, Divide};
use x86_pit::calibrate::{Interval, WatchdogVerdict};
use x86_pit::{CRYSTAL_HZ, CountRefusal, calibrate};

use crate::arch::current::pit::Pit;

#[cfg(feature = "selftest")]
mod selftest;

#[cfg(feature = "selftest")]
pub(crate) use selftest::adjacent_readings_for_test;

pub(crate) const NANOSECONDS_PER_MS: u64 = 1_000_000;

// Calibration and arming both use the divided clock, so this sets only alarm resolution.
const DIVIDE: Divide = Divide::By1;

// A deadline already passed retriggers at most twenty thousand times a second.
const MINIMUM_LEAD_NS: u64 = 50_000;

// Twenty milliseconds: port reads are noise, and well inside the counter's 54.9 ms span.
const WINDOW_TICKS: u16 = (CRYSTAL_HZ / 50) as u16;

const MAX_WINDOW_TICKS: u16 = (CRYSTAL_HZ / 50 + CRYSTAL_HZ / 100) as u16;

// A stalled window costs a retry but cannot contribute to agreement.
const MAX_WINDOWS: u32 = 5;

// Each read is a bus transaction: a dead chip costs seconds, never the harness's timeout.
const MAX_POLLS: u32 = 100_000;

// Require consecutive measurements within one part in this.
const AGREEMENT_DIVISOR: u64 = 64;

// Inside the PIT's unambiguous 54.9 ms span.
const WATCHDOG_NS: u64 = 40 * NANOSECONDS_PER_MS;

const WATCHDOG_FAILURES: usize = 2;

const _: () = assert!(
    CRYSTAL_HZ / 50 + CRYSTAL_HZ / 100 <= u16::MAX as u32,
    "the calibration window must fit the counter"
);

// QEMU models a gigahertz and VMware tens of megahertz; far outside is a corrupted reading.
const BELIEVABLE_APIC_HZ: core::ops::RangeInclusive<u64> = 1_000_000..=50_000_000_000;

const BELIEVABLE_TSC_HZ: core::ops::RangeInclusive<u64> = 100_000_000..=100_000_000_000;

static ORIGIN: AtomicU64 = AtomicU64::new(0);

static TSC_TO_NANOSECONDS: AtomicU64 = AtomicU64::new(0);

static NANOSECONDS_TO_APIC: AtomicU64 = AtomicU64::new(0);

static TSC_HZ: AtomicU64 = AtomicU64::new(0);

// The largest served reading, with `REVOKED` set once the clock is no longer trusted.
static REVOCATION: Clock = Clock::new();

// Scheduler progress past the revocation, advanced by the owner's expiries.
static SCHEDULER_ADVANCE_NS: AtomicU64 = AtomicU64::new(0);

// The processor that calibrated the clock; only it arms and judges the PIT watchdog.
static OWNER: AtomicUsize = AtomicUsize::new(0);

// The owner's `IA32_TSC_ADJUST` at calibration, or `NO_ADJUST` where the register is absent.
static OWNER_ADJUST: AtomicU64 = AtomicU64::new(NO_ADJUST);

const NO_ADJUST: u64 = u64::MAX;

// Each step reads the counter under the lock, so two processors' readings are totally ordered.
static LAST_STEP: SpinLock<Leaf, u64> = SpinLock::new(0);

static WATCHDOG_DISAGREEMENTS: AtomicUsize = AtomicUsize::new(0);

static HARDWARE: SpinLock<Leaf, ClockHardware> = SpinLock::new(ClockHardware::EMPTY);

#[derive(Debug)]
struct ClockHardware {
    pit: Option<Pit>,
    armed: Option<WatchdogArm>,
}

impl ClockHardware {
    const EMPTY: Self = Self {
        pit: None,
        armed: None,
    };
}

#[derive(Clone, Copy, Debug)]
struct WatchdogArm {
    tsc_start: u64,
    pit_start: Option<u16>,
    expected_pit_ticks: u16,
}

fn revoked_at() -> Option<u64> {
    REVOCATION.revoked_at()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum TimeError {
    PitUnavailable,
    LocalTimer(apic::TimerError),
    Implausible,
}

impl fmt::Display for TimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PitUnavailable => {
                formatter.write_str("the interval timer's ports are already claimed")
            }
            Self::LocalTimer(reason) => {
                write!(formatter, "the local timer refused setup: {reason}")
            }
            Self::Implausible => {
                // The failed guard and values make a calibration refusal actionable.
                let (tsc, apic) = last_measurement();
                write!(
                    formatter,
                    "no consistent believable calibration: {} (last window: tsc {tsc} hz, apic {apic} hz)",
                    Refusal::last()
                )
            }
        }
    }
}

impl core::error::Error for TimeError {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Calibration {
    tsc_hz: u64,
    apic_hz: u64,
    invariant: bool,
    cpuid_tsc_hz: Option<u64>,
    cpuid_base_hz: Option<u64>,
}

impl Calibration {
    // Both clocks must agree: a window that fooled one counter fooled both.
    fn agrees_with(self, other: Self) -> bool {
        close(self.tsc_hz, other.tsc_hz) && close(self.apic_hz, other.apic_hz)
    }

    // Advisory: QEMU declines the bit with a steady counter, so its absence only warns.
    pub(crate) const fn counter_is_invariant(self) -> bool {
        self.invariant
    }

    pub(crate) const fn apic_source_hz(self) -> u64 {
        self.apic_hz * DIVIDE.factor() as u64
    }
}

fn close(one: u64, other: u64) -> bool {
    one.abs_diff(other) <= one / AGREEMENT_DIVISOR
}

impl fmt::Display for Calibration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "tickless: counter at {} hz{}, divided apic timer at {} hz",
            self.tsc_hz,
            if self.invariant { " (invariant)" } else { "" },
            self.apic_hz,
        )?;
        formatter.write_str(", measured against pit")?;
        if let Some(cpuid_hz) = self.cpuid_tsc_hz {
            write!(formatter, ", cpuid tsc {cpuid_hz} hz")?;
        }
        if let Some(base_hz) = self.cpuid_base_hz {
            write!(formatter, ", nominal core {base_hz} hz")?;
        }
        Ok(())
    }
}

// Runs before `sti`, so no window is preempted; the timer is left one-shot and stopped.
pub(crate) fn init() -> Result<Calibration, TimeError> {
    assert!(
        !interrupt::are_enabled(),
        "calibration must run before interrupts are enabled"
    );
    let mut pit = Pit::claim().map_err(|_| TimeError::PitUnavailable)?;
    let frequency = cpu::frequency_hints();
    let invariant = cpu::has_invariant_tsc();
    apic::set_timer_divide(DIVIDE);

    let Some(mut calibration) = agreeing_pair(|| measure(&mut pit)) else {
        pit.park();
        return Err(TimeError::Implausible);
    };
    if invariant
        && frequency
            .tsc_hz()
            .is_some_and(|hz| !close(hz, calibration.tsc_hz))
    {
        LAST_REFUSAL.store(Refusal::Disagreed as usize, Ordering::Relaxed);
        pit.park();
        return Err(TimeError::Implausible);
    }
    calibration.cpuid_tsc_hz = frequency.tsc_hz();
    calibration.cpuid_base_hz = frequency.base_hz();
    let (Some(elapsed), Some(countdown)) = (
        Timebase::nanoseconds(calibration.tsc_hz),
        Timebase::ticks(calibration.apic_hz),
    ) else {
        pit.park();
        return Err(TimeError::Implausible);
    };

    // Stopped before unmasking, or the last window's countdown would interrupt on reaching zero.
    let disarmed = match apic::disarm_timer() {
        Ok(disarmed) => disarmed,
        Err(reason) => {
            pit.park();
            return Err(TimeError::LocalTimer(reason));
        }
    };
    if let Err(reason) = apic::set_timer_one_shot(disarmed) {
        pit.park();
        return Err(TimeError::LocalTimer(reason));
    }

    OWNER.store(percpu::processor(), Ordering::Relaxed);
    OWNER_ADJUST.store(
        cpu::counter_adjust().unwrap_or(NO_ADJUST),
        Ordering::Relaxed,
    );
    TSC_HZ.store(calibration.tsc_hz, Ordering::Relaxed);
    NANOSECONDS_TO_APIC.store(countdown.to_bits(), Ordering::Relaxed);
    ORIGIN.store(cpu::timestamp(), Ordering::Relaxed);
    // The conversion publishes the origin with it: a reader that sees one sees both.
    TSC_TO_NANOSECONDS.store(elapsed.to_bits(), Ordering::Release);
    *HARDWARE.lock_leaf() = ClockHardware {
        pit: Some(pit),
        armed: None,
    };
    Ok(calibration)
}

fn agreeing_pair(mut sample: impl FnMut() -> Option<Calibration>) -> Option<Calibration> {
    let mut candidate: Option<Calibration> = None;
    let mut measured = 0;
    let mut discarded = 0;
    while measured < MAX_WINDOWS && discarded < MAX_WINDOWS {
        let Some(current) = sample() else {
            candidate = None;
            discarded += 1;
            continue;
        };
        measured += 1;
        if candidate.is_some_and(|previous| previous.agrees_with(current)) {
            return Some(current);
        }
        candidate = Some(current);
    }
    if measured > 0 {
        LAST_REFUSAL.store(Refusal::Disagreed as usize, Ordering::Relaxed);
    }
    None
}

fn measure(pit: &mut Pit) -> Option<Calibration> {
    match measured(pit) {
        Ok(calibration) => Some(calibration),
        Err(why) => {
            LAST_REFUSAL.store(why as usize, Ordering::Relaxed);
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Refusal {
    None = 0,
    CrystalStepped = 1,
    NeverClosed = 2,
    CounterWentBack = 3,
    Overshot = 4,
    NotBelievable = 5,
    Disagreed = 6,
    CrystalUnloaded = 7,
    CrystalTerminal = 8,
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => formatter.write_str("nothing was measured"),
            Self::CrystalStepped => formatter.write_str("the crystal count moved backwards"),
            Self::NeverClosed => {
                formatter.write_str("the window never closed; the crystal may not be counting")
            }
            Self::CounterWentBack => {
                formatter.write_str("a counter read backwards across the window")
            }
            Self::Overshot => formatter.write_str("the window overshot its bound"),
            Self::NotBelievable => formatter.write_str("a measured rate is outside belief"),
            Self::Disagreed => {
                formatter.write_str("no agreeing pair of believable windows was admitted")
            }
            Self::CrystalUnloaded => formatter.write_str("the crystal did not load its count"),
            Self::CrystalTerminal => formatter.write_str("the crystal reached terminal count"),
        }
    }
}

impl core::error::Error for Refusal {}

impl From<CountRefusal> for Refusal {
    fn from(refusal: CountRefusal) -> Self {
        match refusal {
            CountRefusal::Unloaded => Self::CrystalUnloaded,
            CountRefusal::Terminal => Self::CrystalTerminal,
        }
    }
}

impl Refusal {
    pub(crate) fn last() -> Self {
        match LAST_REFUSAL.load(Ordering::Relaxed) {
            1 => Self::CrystalStepped,
            2 => Self::NeverClosed,
            3 => Self::CounterWentBack,
            4 => Self::Overshot,
            5 => Self::NotBelievable,
            6 => Self::Disagreed,
            7 => Self::CrystalUnloaded,
            8 => Self::CrystalTerminal,
            _ => Self::None,
        }
    }
}

static LAST_REFUSAL: AtomicUsize = AtomicUsize::new(0);

static LAST_APIC_HZ: AtomicU64 = AtomicU64::new(0);
static LAST_TSC_HZ: AtomicU64 = AtomicU64::new(0);

fn last_measurement() -> (u64, u64) {
    (
        LAST_TSC_HZ.load(Ordering::Relaxed),
        LAST_APIC_HZ.load(Ordering::Relaxed),
    )
}

fn measured(pit: &mut Pit) -> Result<Calibration, Refusal> {
    // Free-running from the top, still masked: 32 bits at even 5 GHz is 0.86 s, forty windows.
    apic::arm_timer(u32::MAX);
    pit.start_measurement();

    let pit_start = pit.running_count()?;
    let apic_start = apic::timer_current_count();
    let tsc_start = cpu::timestamp();

    let mut previous = pit_start;
    let mut polls = 0;
    loop {
        let count = pit.running_count()?;
        if count > previous {
            return Err(Refusal::CrystalStepped);
        }
        previous = count;
        if pit_start - count >= WINDOW_TICKS {
            break;
        }
        polls += 1;
        if polls >= MAX_POLLS {
            return Err(Refusal::NeverClosed);
        }
        core::hint::spin_loop();
    }

    // The same order as the opening reads, so each clock's window spans the same read costs.
    let pit_end = pit.running_count()?;
    let apic_end = apic::timer_current_count();
    let tsc_end = cpu::timestamp();
    if pit_end > previous {
        return Err(Refusal::CrystalStepped);
    }

    // The APIC counts down and the timestamp counter up, the only difference between the two.
    let apic_counted = u64::from(
        apic_start
            .checked_sub(apic_end)
            .ok_or(Refusal::CounterWentBack)?,
    );
    let tsc_counted = tsc_end
        .checked_sub(tsc_start)
        .ok_or(Refusal::CounterWentBack)?;
    let pit_ticks = pit_start - pit_end;
    if !(WINDOW_TICKS..=MAX_WINDOW_TICKS).contains(&pit_ticks) {
        return Err(Refusal::Overshot);
    }

    let apic_hz = calibrate::measured_hz(apic_counted, pit_ticks);
    let tsc_hz = calibrate::measured_hz(tsc_counted, pit_ticks);
    // Recorded whether or not believed: which number was wrong is the whole diagnosis.
    LAST_APIC_HZ.store(apic_hz, Ordering::Relaxed);
    LAST_TSC_HZ.store(tsc_hz, Ordering::Relaxed);
    if !BELIEVABLE_APIC_HZ.contains(&apic_hz) || !BELIEVABLE_TSC_HZ.contains(&tsc_hz) {
        return Err(Refusal::NotBelievable);
    }
    Ok(Calibration {
        tsc_hz,
        apic_hz,
        invariant: cpu::has_invariant_tsc(),
        cpuid_tsc_hz: None,
        cpuid_base_hz: None,
    })
}

// Lock-free, so a trap handler may call it; a revoked clock freezes at its last trusted reading.
pub(crate) fn now_ns() -> u64 {
    if let Some(at) = revoked_at() {
        return at;
    }
    let current = raw_now_ns();
    revoked_at().unwrap_or(current)
}

fn raw_now_ns() -> u64 {
    let elapsed = published();
    let timestamp = cpu::timestamp();
    let origin = ORIGIN.load(Ordering::Relaxed);
    if elapsed.is_calibrated() && timestamp < origin {
        if REVOCATION.revoke() {
            percpu::send_reschedule(OWNER.load(Ordering::Relaxed));
        }
        return revoked_at().unwrap_or(0);
    }
    REVOCATION.observe(elapsed.elapsed(origin, timestamp))
}

// Acquire on the conversion orders the origin read after it, on any processor.
fn published() -> Timebase {
    Timebase::from_bits(TSC_TO_NANOSECONDS.load(Ordering::Acquire))
}

// Scheduler progress only: after revocation it advances per owner expiry while `now_ns` freezes.
pub(crate) fn scheduler_now_ns() -> u64 {
    let frozen = |at: u64| at.saturating_add(SCHEDULER_ADVANCE_NS.load(Ordering::Acquire));
    if let Some(at) = revoked_at() {
        return frozen(at);
    }
    let current = raw_now_ns();
    revoked_at().map_or(current, frozen)
}

// Another processor's alarm counts at the owner's measured rate on its own one-shot timer.
pub(crate) fn join_timer() -> Result<(), apic::TimerError> {
    apic::set_timer_divide(DIVIDE);
    apic::set_timer_one_shot(apic::disarm_timer()?)
}

fn owns_clock() -> bool {
    percpu::processor() == OWNER.load(Ordering::Relaxed)
}

pub(crate) fn recovery_deadline(now: u64) -> Option<u64> {
    (owns_clock() && revoked_at().is_some()).then(|| now.saturating_add(WATCHDOG_NS))
}

pub(crate) fn counter_hz() -> u64 {
    TSC_HZ.load(Ordering::Relaxed)
}

pub(crate) fn counter_ticks(ns: u64) -> u64 {
    published().invert(ns)
}

// The reading of a counter as `now_ns` counts, whether or not the clock is still trusted.
pub(crate) fn counter_ns(counter: u64) -> u64 {
    published().elapsed(ORIGIN.load(Ordering::Relaxed), counter)
}

// The least reading of the processor's counter at which `now_ns` answers at least this.
pub(crate) fn counter_at(ns: u64) -> u64 {
    let ticks = counter_ticks(ns);
    ORIGIN.load(Ordering::Relaxed).saturating_add(ticks)
}

pub(crate) fn uptime_ms() -> u64 {
    now_ns() / NANOSECONDS_PER_MS
}

// Anything that means to wait must ask first: with no clock a wait is a hang.
pub(crate) fn is_calibrated() -> bool {
    published().is_calibrated() && revoked_at().is_none()
}

pub(crate) fn arm_at(deadline_ns: u64) {
    let countdown = Timebase::from_bits(NANOSECONDS_TO_APIC.load(Ordering::Relaxed));
    if !countdown.is_calibrated() {
        disarm();
        return;
    }
    let lead = deadline_ns
        .saturating_sub(scheduler_now_ns())
        .clamp(MINIMUM_LEAD_NS, WATCHDOG_NS);
    let Some(pit_countdown) = Timebase::ticks(CRYSTAL_HZ.into()) else {
        disarm();
        return;
    };
    let Some(expected_pit_ticks) = u16::try_from(pit_countdown.convert(lead)).ok() else {
        disarm();
        return;
    };
    if !owns_clock() {
        apic::arm_timer(timer::initial_count(countdown.convert(lead)));
        return;
    }
    let mut hardware = HARDWARE.lock_leaf();
    hardware.armed = hardware.pit.as_mut().map(|pit| {
        pit.start_measurement();
        WatchdogArm {
            pit_start: pit.running_count().ok(),
            tsc_start: cpu::timestamp(),
            expected_pit_ticks,
        }
    });
    apic::arm_timer(timer::initial_count(countdown.convert(lead)));
}

pub(crate) fn disarm() {
    if owns_clock() {
        HARDWARE.lock_leaf().armed = None;
    }
    stop_apic_timer();
}

fn stop_apic_timer() {
    // No conversion means no countdown was admitted; losing an admitted timer is fatal.
    match apic::disarm_timer() {
        Ok(_) => {}
        Err(apic::TimerError::Unavailable)
            if !Timebase::from_bits(NANOSECONDS_TO_APIC.load(Ordering::Relaxed))
                .is_calibrated() => {}
        Err(reason) => panic!("the local timer would not stop: {reason}"),
    }
}

// Trap context: nothing here may log.
pub(crate) fn on_expiry() {
    if !owns_clock() {
        return;
    }
    let apic_remaining = apic::timer_current_count();
    if apic_remaining != 0 {
        return;
    }
    let tsc_end = cpu::timestamp();
    let (arm, interval) = {
        let mut hardware = HARDWARE.lock_leaf();
        let Some(arm) = hardware.armed.take() else {
            return;
        };
        let interval = hardware.pit.as_mut().map_or(Interval::Invalid, |pit| {
            Interval::from_counts(arm.pit_start, pit.running_count())
        });
        (arm, interval)
    };
    if revoked_at().is_some() {
        advance_scheduler(interval.lower_bound());
        return;
    }
    let verdict = calibrate::watchdog_verdict(
        apic_remaining,
        tsc_end.checked_sub(arm.tsc_start),
        interval,
        arm.expected_pit_ticks,
        TSC_HZ.load(Ordering::Relaxed),
    );
    act_on_watchdog(verdict);
}

fn advance_scheduler(pit_ticks: u16) {
    let Some(conversion) = Timebase::nanoseconds(CRYSTAL_HZ.into()) else {
        return;
    };
    let elapsed = conversion.convert(u64::from(pit_ticks.max(1)));
    assert!(
        SCHEDULER_ADVANCE_NS
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |now| {
                Some(now.saturating_add(elapsed))
            })
            .is_ok(),
        "the scheduler clock refused an unconditional advance"
    );
}

fn act_on_watchdog(verdict: WatchdogVerdict) {
    match verdict {
        WatchdogVerdict::Stable | WatchdogVerdict::Inconclusive => {
            WATCHDOG_DISAGREEMENTS.store(0, Ordering::Release);
        }
        WatchdogVerdict::Disagreed => {
            let failures = WATCHDOG_DISAGREEMENTS.fetch_add(1, Ordering::AcqRel) + 1;
            if failures >= WATCHDOG_FAILURES {
                revoke();
            }
        }
    }
}

fn revoke() -> bool {
    if !REVOCATION.revoke() {
        return false;
    }
    disarm();
    true
}

// A processor joins only if its counter shares the owner's offset and the step test saw no warp.
pub(crate) fn counter_matches_owner() -> bool {
    cpu::counter_adjust().unwrap_or(NO_ADJUST) == OWNER_ADJUST.load(Ordering::Relaxed)
}

// Run on the owner and the joining processor at once; false if either saw the counter go back.
pub(crate) fn counter_steps_forward(rounds: u32) -> bool {
    let mut forward = true;
    for _ in 0..rounds {
        let mut last = LAST_STEP.lock_leaf();
        let now = cpu::timestamp();
        forward &= now >= *last;
        *last = now.max(*last);
    }
    forward
}
