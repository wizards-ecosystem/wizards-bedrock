use core::sync::atomic::{AtomicU64, Ordering};

use tlb_generation::{Action, CpuSet, Extent, Shootdown, advance, catch_up};

use super::super::{cpu, interrupt, percpu};
use super::AddressSpaceRoots;
use crate::sync::ThreadContext;

// Every shootdown takes the next generation; a processor records the newest one it flushed for.
static REQUESTED: AtomicU64 = AtomicU64::new(0);

// Counter ticks a flush may wait before it is reported: about a millisecond at 1 GHz.
const SLOW_TICKS: u64 = 1 << 20;

// Processors that may hold a stale translation, by index, and the generation each must reach.
#[derive(PartialEq, Eq, Debug)]
#[must_use = "a translation may survive until the flush completes"]
pub struct Flush(Shootdown);

impl Flush {
    pub const fn none() -> Self {
        Self(Shootdown::pending(CpuSet::empty(), 0))
    }

    pub const fn merge(&mut self, other: Self) {
        self.0 = self.0.merge(other.0);
    }

    pub(crate) const fn duplicate(&self) -> Self {
        Self(self.0)
    }

    // Every other processor past the newest shootdown requested so far, so past every earlier one.
    pub(crate) fn barrier() -> Self {
        // The processor left out must still be this one when the generation is read.
        let disabled = interrupt::disable();
        let others = CpuSet::from_bits(percpu::others());
        let newest = REQUESTED.load(Ordering::Acquire);
        disabled.restore();
        Self(Shootdown::pending(others, newest))
    }

    pub fn is_complete(&self) -> bool {
        self.laggards() == 0
    }

    pub fn wait(self, context: &mut ThreadContext) {
        let _ = context;
        self.settle();
    }

    fn laggards(&self) -> u64 {
        percpu::behind(self.0)
    }

    // Waits only where the statement allows: interrupts on and no spin lock held.
    pub(crate) fn settle(self) {
        if self.is_complete() {
            return;
        }
        assert!(
            interrupt::are_enabled() && !crate::sync::holds_spin_lock(),
            "a flush is awaited only with interrupts on and no spin lock held"
        );
        // A merged token may name a processor that answered an older generation; ask it again.
        percpu::send_shootdown(self.laggards());
        let start = cpu::timestamp();
        let mut reported = false;
        loop {
            // Read first, so whoever is still behind after it is late itself.
            let is_late = cpu::timestamp().wrapping_sub(start) > SLOW_TICKS;
            let laggards = self.laggards();
            if laggards == 0 {
                return;
            }
            if is_late && !reported {
                reported = true;
                (interrupt::handlers().on_slow_flush)(laggards);
            }
            core::hint::spin_loop();
        }
    }
}

fn shoot(targets: u64) -> Flush {
    if targets == 0 {
        return Flush::none();
    }
    let Ok(previous) = REQUESTED.fetch_update(Ordering::AcqRel, Ordering::Acquire, advance) else {
        panic!("shootdown generations exhausted");
    };
    percpu::send_shootdown(targets);
    Flush(Shootdown::pending(CpuSet::from_bits(targets), previous + 1))
}

pub(super) fn kernel() -> Flush {
    shoot(percpu::queue_kernel_invalidations())
}

pub(super) fn user(roots: AddressSpaceRoots) -> Flush {
    shoot(percpu::queue_user_invalidations(
        roots.full_root(),
        roots.context(),
    ))
}

pub(super) fn borrowed(roots: AddressSpaceRoots) -> Flush {
    shoot(percpu::queue_borrowed_roots(Some(roots.full_root())))
}

// Complete once no other processor runs on a user root it only borrows.
pub fn recall_borrowed() -> Flush {
    shoot(percpu::queue_borrowed_roots(None))
}

// Requests queue their masks before publishing a generation, so this drain covers `latest`.
pub(crate) fn answer() {
    let latest = REQUESTED.load(Ordering::Acquire);
    let seen = percpu::current().flushed();
    if let (Action::Whole | Action::Range, newest) = catch_up(seen, latest, latest, Extent::Whole) {
        percpu::current().finish_invalidations();
        percpu::current().record_flush(newest);
    }
}
