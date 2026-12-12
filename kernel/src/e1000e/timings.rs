use core::fmt;

use native_abi::witness::e1000e::{BATCHES_PER_CPU, WARMUP};
use wost::sync::{Leaf, SpinLock};

use crate::{info, time};

static ACTIVE: SpinLock<Leaf, Option<Sample>> = SpinLock::new(None);

#[derive(Debug)]
struct Sample {
    mode: &'static str,
    cpu: usize,
    batches: usize,
    current: Option<Batch>,
    publication: Interval,
    last_irq: Interval,
    wake: Interval,
    dispatch: Interval,
}

#[derive(Debug)]
struct Batch {
    started: u64,
    last_irq: Option<u64>,
    woken: Option<u64>,
}

#[derive(Default, Debug)]
struct Interval {
    observations: u64,
    total: u64,
    max: u64,
}

impl Interval {
    fn observe(&mut self, elapsed: u64) {
        self.total = self.total.saturating_add(elapsed);
        self.max = self.max.max(elapsed);
        self.observations += 1;
    }
}

impl fmt::Display for Interval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mean = self.total.checked_div(self.observations).unwrap_or(0);
        write!(f, "{}/{mean}/{}", self.observations, self.max)
    }
}

pub(super) fn begin(mode: &'static str, cpu: usize) {
    *ACTIVE.lock_leaf() = Some(Sample {
        mode,
        cpu,
        batches: 0,
        current: None,
        publication: Interval::default(),
        last_irq: Interval::default(),
        wake: Interval::default(),
        dispatch: Interval::default(),
    });
}

pub(super) fn finish() {
    let sample = ACTIVE.lock_leaf().take();
    if let Some(sample) = sample {
        let Sample {
            mode,
            cpu,
            publication,
            last_irq,
            wake,
            dispatch,
            ..
        } = sample;
        info!(
            "e1000e-timings: mode={mode} cpu={cpu} publish={publication} last_irq={last_irq} irq_to_wake={wake} wake_to_dispatch={dispatch}"
        );
    }
}

pub(super) fn publishing() {
    let started = time::now_ns();
    if let Some(sample) = ACTIVE.lock_leaf().as_mut() {
        if (WARMUP..BATCHES_PER_CPU).contains(&sample.batches) {
            sample.current = Some(Batch {
                started,
                last_irq: None,
                woken: None,
            });
        }
        sample.batches += 1;
    }
}

pub(super) fn published() {
    let now = time::now_ns();
    if let Some(sample) = ACTIVE.lock_leaf().as_mut()
        && let Some(batch) = &sample.current
    {
        sample
            .publication
            .observe(now.saturating_sub(batch.started));
    }
}

pub(super) fn interrupt(entered: u64, woken: usize) {
    let now = time::now_ns();
    if let Some(sample) = ACTIVE.lock_leaf().as_mut()
        && let Some(batch) = &mut sample.current
    {
        batch.last_irq = Some(entered);
        if woken != 0 {
            sample.wake.observe(now.saturating_sub(entered));
            batch.woken = Some(now);
        }
    }
}

pub(super) fn dispatched() {
    let now = time::now_ns();
    if let Some(sample) = ACTIVE.lock_leaf().as_mut()
        && let Some(batch) = &mut sample.current
        && let Some(woken) = batch.woken.take()
    {
        sample.dispatch.observe(now.saturating_sub(woken));
    }
}

pub(super) fn completed() {
    if let Some(sample) = ACTIVE.lock_leaf().as_mut()
        && let Some(batch) = sample.current.take()
        && let Some(end) = batch.last_irq
    {
        sample.last_irq.observe(end.saturating_sub(batch.started));
    }
}
