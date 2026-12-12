use core::sync::atomic::{AtomicU64, Ordering, fence};

use world_tree::NodeRef;

use super::{Resolved, RunQueue, sched, this_processor};
use crate::processors::MAX_PROCESSORS;
use crate::time;

static EPOCH: AtomicU64 = AtomicU64::new(0);
static WORLDS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static CPUS: [Cpu; MAX_PROCESSORS] = [const { Cpu::new() }; MAX_PROCESSORS];
pub(super) const SAMPLE_CPUS: usize = 4;

const PHASE_MASK: u64 = 3;
const ACTIVE: u64 = 2;

#[derive(Clone, Copy, Debug)]
struct Watch {
    epoch: u64,
    worlds: [NodeRef; 2],
}

#[derive(Debug)]
pub(super) struct ServiceTrace(Watch);

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct View {
    pub(super) closed: [u64; 2],
    pub(super) projected: [u64; 2],
    pub(super) selected: [u64; 2],
}

#[derive(Clone, Copy, Debug, Default)]
struct Publication {
    sequence: u64,
    closed: [u64; 2],
    opened: u64,
    payer: u64,
}

#[derive(Debug)]
struct Cpu {
    sequence: AtomicU64,
    epoch: AtomicU64,
    closed: [AtomicU64; 2],
    opened: AtomicU64,
    payer: AtomicU64,
    choice_epoch: AtomicU64,
    choices: [AtomicU64; 2],
}

impl Cpu {
    const fn new() -> Self {
        Self {
            sequence: AtomicU64::new(0),
            epoch: AtomicU64::new(0),
            closed: [const { AtomicU64::new(0) }; 2],
            opened: AtomicU64::new(0),
            payer: AtomicU64::new(0),
            choice_epoch: AtomicU64::new(0),
            choices: [const { AtomicU64::new(0) }; 2],
        }
    }

    fn capture(&self, epoch: u64) -> Option<Publication> {
        let sequence = self.sequence.load(Ordering::Acquire);
        if sequence & 1 != 0 || self.epoch.load(Ordering::Relaxed) != epoch {
            return None;
        }
        let publication = Publication {
            sequence,
            closed: self
                .closed
                .each_ref()
                .map(|value| value.load(Ordering::Relaxed)),
            opened: self.opened.load(Ordering::Relaxed),
            payer: self.payer.load(Ordering::Relaxed),
        };
        fence(Ordering::Acquire);
        (self.sequence.load(Ordering::Relaxed) == sequence).then_some(publication)
    }
}

impl ServiceTrace {
    pub(super) fn begin(worlds: [NodeRef; 2]) -> Self {
        let Ok(current) = EPOCH.fetch_update(Ordering::AcqRel, Ordering::Relaxed, |current| {
            (current & PHASE_MASK == 0 && current <= u64::MAX - 4).then_some(current + 1)
        }) else {
            panic!("service trace already active or exhausted");
        };
        let epoch = current + ACTIVE;
        for (word, node) in WORLDS.iter().zip(worlds) {
            word.store(encode(node), Ordering::Relaxed);
        }
        EPOCH.store(epoch, Ordering::Release);
        Self(Watch { epoch, worlds })
    }

    pub(super) fn sample(&self, cpus: &[usize]) -> Option<(u64, [View; SAMPLE_CPUS])> {
        if cpus.len() > SAMPLE_CPUS || !time::is_calibrated() {
            return None;
        }
        let epoch = self.0.epoch;
        let mut captured = [Publication::default(); SAMPLE_CPUS];
        for (&cpu, publication) in cpus.iter().zip(&mut captured) {
            *publication = CPUS.get(cpu)?.capture(epoch)?;
        }
        let now = time::now_ns();
        fence(Ordering::Acquire);
        let mut views = [View::default(); SAMPLE_CPUS];
        for ((&cpu, publication), view) in cpus.iter().zip(captured).zip(&mut views) {
            let entry = &CPUS[cpu];
            if entry.sequence.load(Ordering::Acquire) != publication.sequence {
                return None;
            }
            let mut projected = publication.closed;
            if let Some(side) = publication.payer.checked_sub(1) {
                let projected = projected.get_mut(side as usize)?;
                *projected = projected.checked_add(now.checked_sub(publication.opened)?)?;
            }
            let selected = if entry.choice_epoch.load(Ordering::Acquire) == epoch {
                entry
                    .choices
                    .each_ref()
                    .map(|value| value.load(Ordering::Relaxed))
            } else {
                [0; 2]
            };
            *view = View {
                closed: publication.closed,
                projected,
                selected,
            };
        }
        (time::is_calibrated() && EPOCH.load(Ordering::Acquire) == epoch).then_some((now, views))
    }
}

impl Drop for ServiceTrace {
    fn drop(&mut self) {
        EPOCH.store(self.0.epoch + 2, Ordering::Release);
    }
}

fn encode(node: NodeRef) -> u64 {
    u64::from(node.generation) << 32 | u64::from(node.node)
}

fn watch() -> Option<Watch> {
    let epoch = EPOCH.load(Ordering::Acquire);
    if epoch & PHASE_MASK != ACTIVE || !time::is_calibrated() {
        return None;
    }
    let worlds = WORLDS.each_ref().map(|word| {
        let bits = word.load(Ordering::Relaxed);
        NodeRef {
            node: bits as u32,
            generation: (bits >> 32) as u32,
        }
    });
    fence(Ordering::Acquire);
    (EPOCH.load(Ordering::Relaxed) == epoch).then_some(Watch { epoch, worlds })
}

pub(super) fn publish(queue: &RunQueue) {
    let Some(watch) = watch() else {
        return;
    };
    let (opened, payer) = queue
        .current
        .as_ref()
        .filter(|thread| !queue.is_idle(thread.at))
        .map_or((0, 0), |thread| {
            sched(thread, |state| {
                let world = state.world(&thread._world);
                let path = world.scheduler_path();
                let side = watch.worlds.iter().position(|&watched| {
                    world.node() == watched
                        || (0..path.depth()).any(|distance| path.nearest(distance) == Some(watched))
                });
                (state.started, side.map_or(0, |side| side as u64 + 1))
            })
        });
    let entry = &CPUS[this_processor()];
    entry.sequence.fetch_add(1, Ordering::AcqRel);
    entry.epoch.store(watch.epoch, Ordering::Relaxed);
    entry.opened.store(opened, Ordering::Relaxed);
    entry.payer.store(payer, Ordering::Relaxed);
    for (cell, world) in entry.closed.iter().zip(watch.worlds) {
        cell.store(queue.accounts.consumed(world), Ordering::Relaxed);
    }
    entry.sequence.fetch_add(1, Ordering::Release);
}

pub(super) fn selected(queue: &RunQueue, thread: &Resolved) {
    let Some(watch) = watch() else {
        return;
    };
    let (account, _) = RunQueue::account(thread);
    let Some(side) = watch.worlds.iter().position(|&world| world == account) else {
        return;
    };
    if !watch
        .worlds
        .into_iter()
        .all(|world| queue.accounts.active_for_trace(world))
    {
        return;
    }
    let entry = &CPUS[this_processor()];
    if entry.choice_epoch.load(Ordering::Relaxed) != watch.epoch {
        entry
            .choices
            .iter()
            .for_each(|choice| choice.store(0, Ordering::Relaxed));
        entry.choice_epoch.store(watch.epoch, Ordering::Release);
    }
    entry.choices[side].fetch_add(1, Ordering::Relaxed);
}
