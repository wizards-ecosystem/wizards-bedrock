use core::sync::atomic::{AtomicU64, Ordering};

use world_tree::NodeRef;

use crate::thread::ThreadContext;
use crate::wait::WaitQueue;

const READERS: u64 = (1 << 31) - 1;
const WRITER: u64 = 1 << 31;
const WAITING: u64 = 1 << 32;

#[derive(Debug)]
pub(crate) struct MappingGate {
    state: AtomicU64,
    waiters: WaitQueue,
}

struct PendingWriter<'gate> {
    gate: &'gate MappingGate,
    waiting: bool,
}

impl Drop for PendingWriter<'_> {
    fn drop(&mut self) {
        if self.waiting {
            self.gate.state.fetch_sub(WAITING, Ordering::AcqRel);
            self.gate.waiters.wake_all();
        }
    }
}

impl MappingGate {
    pub(crate) const fn new() -> Self {
        Self {
            state: AtomicU64::new(0),
            waiters: WaitQueue::new(),
        }
    }

    pub(crate) fn read(
        &self,
        context: &mut ThreadContext,
        world: NodeRef,
    ) -> Option<MappingPermit<'_>> {
        loop {
            let state = self.state.load(Ordering::Acquire);
            if state & !READERS == 0 && state & READERS != READERS {
                if self
                    .state
                    .compare_exchange_weak(state, state + 1, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    return Some(MappingPermit {
                        gate: self,
                        world,
                        exclusive: false,
                    });
                }
                continue;
            }
            self.waiters.wait_unless(context, || {
                let state = self.state.load(Ordering::Acquire);
                state & !READERS == 0 && state & READERS != READERS
            });
            if crate::world::current_is_dying() {
                return None;
            }
        }
    }

    pub(crate) fn write(
        &self,
        context: &mut ThreadContext,
        world: NodeRef,
    ) -> Option<MappingPermit<'_>> {
        self.state
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |state| {
                (state >> 32 != u64::from(u32::MAX)).then_some(state + WAITING)
            })
            .unwrap_or_else(|_| panic!("a mapping gate exhausted its waiting writers"));
        let mut pending = PendingWriter {
            gate: self,
            waiting: true,
        };
        loop {
            let state = self.state.load(Ordering::Acquire);
            if state & (READERS | WRITER) == 0 {
                if self
                    .state
                    .compare_exchange_weak(
                        state,
                        state - WAITING + WRITER,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    pending.waiting = false;
                    return Some(MappingPermit {
                        gate: self,
                        world,
                        exclusive: true,
                    });
                }
                continue;
            }
            self.waiters.wait_unless(context, || {
                self.state.load(Ordering::Acquire) & (READERS | WRITER) == 0
            });
            if crate::world::current_is_dying() {
                return None;
            }
        }
    }
}

pub(crate) struct MappingPermit<'gate> {
    gate: &'gate MappingGate,
    world: NodeRef,
    exclusive: bool,
}

impl MappingPermit<'_> {
    pub(crate) fn belongs_to(&self, world: NodeRef) -> bool {
        self.world == world
    }

    pub(crate) fn is_exclusive(&self) -> bool {
        self.exclusive
    }
}

impl Drop for MappingPermit<'_> {
    fn drop(&mut self) {
        if self.exclusive {
            let previous = self.gate.state.fetch_and(!WRITER, Ordering::AcqRel);
            assert!(previous & WRITER != 0, "a mapping gate lost its writer");
            self.gate.waiters.wake_all();
        } else {
            let previous = self.gate.state.fetch_sub(1, Ordering::AcqRel);
            assert!(previous & READERS != 0, "a mapping gate lost its reader");
            if previous & READERS == 1 {
                self.gate.waiters.wake_all();
            }
        }
    }
}
