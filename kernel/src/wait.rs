use core::sync::atomic::{AtomicBool, Ordering};

use crate::thread::{self, ThreadContext, WaitLinks, WaitList};

// Waiters are threads linked through their own records under this list's lock, so a wake
// allocates nothing.
#[derive(Debug)]
pub(crate) struct WaitQueue {
    links: WaitList,
    // Set by a waker that wakes one waiter for all; the first thread to leave its wait after that
    // wakes the rest.
    passed_on: AtomicBool,
}

impl WaitQueue {
    pub(crate) const fn new() -> Self {
        Self {
            links: WaitList::new(WaitLinks::new()),
            passed_on: AtomicBool::new(false),
        }
    }

    // `ready` runs under the list's lock, so it must only read state.
    pub(crate) fn wait_unless(&self, context: &mut ThreadContext, ready: impl Fn() -> bool) {
        thread::wait_on(context, &self.links, None, ready);
    }

    // As `wait_unless`, but the wait also ends at `until` on the kernel clock.
    pub(crate) fn wait_until(
        &self,
        context: &mut ThreadContext,
        until: Option<u64>,
        ready: impl Fn() -> bool,
    ) {
        thread::wait_on(context, &self.links, until, ready);
    }

    // As `wait_until`, handing the processor to `to` when the wait blocks.
    pub(crate) fn wait_handing(
        &self,
        context: &mut ThreadContext,
        until: Option<u64>,
        ready: impl Fn() -> bool,
        to: Option<thread::Sleeper>,
    ) {
        thread::wait_handing(context, &self.links, until, ready, to);
    }

    // Safe from a trap handler.
    pub(crate) fn wake_all(&self) -> usize {
        thread::wake_waiters(&self.links)
    }

    // The oldest waiter, at a cost that does not grow with the list.
    pub(crate) fn wake_one(&self) {
        thread::wake_first(&self.links);
    }

    // Every waiter, at the cost of one: the woken thread wakes the rest in its own context. Each
    // thread that leaves a wait here must call `pass_on` before it waits again or returns.
    pub(crate) fn wake_from_outside(&self) {
        // A swap, so whoever takes the mark sees everything written before any waker set it.
        self.passed_on.swap(true, Ordering::AcqRel);
        self.wake_one();
    }

    pub(crate) fn pass_on(&self) {
        if self.passed_on.swap(false, Ordering::AcqRel) {
            self.wake_all();
        }
    }
}
