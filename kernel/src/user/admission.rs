use core::fmt;

use wost::arch::current::{cpu, xstate};

#[derive(Debug)]
pub(crate) enum Refusal {
    NoInterruptAdmission,
    NoUserIsolation,
    NoExecuteProtection,
    UntrappedCounter,
    NoExtendedState,
    NoClock,
    NoRandomness,
    NoServiceWorker,
    UnguardedBootStack,
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoInterruptAdmission => {
                formatter.write_str("maskable interrupts are not admitted; ring 3 is closed")
            }
            Self::NoUserIsolation => {
                formatter.write_str("no admitted user isolation mode; ring 3 is closed")
            }
            Self::NoExecuteProtection => {
                formatter.write_str("no execute protection; ring 3 is closed")
            }
            Self::UntrappedCounter => {
                formatter.write_str("the counter is not trapped; ring 3 is closed")
            }
            Self::NoExtendedState => {
                formatter.write_str("no isolated extended state; ring 3 is closed")
            }
            Self::NoClock => formatter.write_str("no calibrated clock; ring 3 is closed"),
            Self::NoRandomness => {
                formatter.write_str("the random generator is not seeded; ring 3 is closed")
            }
            Self::NoServiceWorker => formatter.write_str("no service worker; ring 3 is closed"),
            Self::UnguardedBootStack => {
                formatter.write_str("the boot thread has no guarded stack; ring 3 is closed")
            }
        }
    }
}

pub(super) fn isolation() -> Result<bool, Refusal> {
    if !crate::interrupts::maskable_interrupts_are_ready() {
        return Err(Refusal::NoInterruptAdmission);
    }
    if !crate::user_launch_is_safe() {
        return Err(Refusal::UnguardedBootStack);
    }
    let isolation = crate::interrupts::user_isolation();
    if !cpu::Protections::enabled().nx {
        return Err(Refusal::NoExecuteProtection);
    }
    if !crate::counter_trap_is_established() {
        return Err(Refusal::UntrappedCounter);
    }
    if !xstate::user_state_is_isolated() {
        return Err(Refusal::NoExtendedState);
    }
    if !crate::time::is_calibrated() {
        return Err(Refusal::NoClock);
    }
    if !crate::random::is_ready() {
        return Err(Refusal::NoRandomness);
    }
    if !crate::queue::worker_is_ready() {
        return Err(Refusal::NoServiceWorker);
    }
    match isolation {
        crate::interrupts::UserIsolation::Closed => Err(Refusal::NoUserIsolation),
        crate::interrupts::UserIsolation::Shared => Ok(false),
        crate::interrupts::UserIsolation::Paired => Ok(true),
    }
}
