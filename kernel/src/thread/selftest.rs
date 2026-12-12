use core::hint::spin_loop;
use core::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use world_tree::{Limits, NodeRef};
use wost::arch::current::cpu::CounterAccess;

use super::{Prepared, ThreadContext, create, mark_runnable_on, resolved, sched, yield_now};
use crate::selftest::runs_until;
use crate::world::{self, Request, Time, registry};

pub(super) static RETIREMENTS: AtomicUsize = AtomicUsize::new(0);

// Threads made and not yet reaped.
pub(super) static LIVE: AtomicUsize = AtomicUsize::new(0);

pub(crate) fn live() -> usize {
    LIVE.load(Ordering::Acquire)
}

pub(crate) fn retirements() -> usize {
    RETIREMENTS.load(Ordering::Acquire)
}

static STOP: AtomicBool = AtomicBool::new(false);
static SERVICE: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

pub(super) fn sample_time(index: usize, elapsed: u64) {
    SERVICE[index].fetch_add(elapsed, Ordering::Relaxed);
}

fn spinner(_: &mut ThreadContext, _: usize) {
    while !STOP.load(Ordering::Acquire) {
        spin_loop();
    }
}

fn child(context: &mut ThreadContext, parent: NodeRef, branches: u32) -> Option<NodeRef> {
    world::create(
        context,
        parent,
        Request {
            per_colour: if branches == 0 { 36 } else { 120 },
            mask: 0,
            limits: Limits {
                descendants: branches,
                threads: 2 + branches * 2,
                handles: 0,
            },
            time: Time {
                precision_ns: 0,
                counter: CounterAccess::Trapped,
            },
        },
    )
    .ok()
}

fn start(context: &mut ThreadContext, world: NodeRef, index: usize) -> bool {
    let Ok(thread) = create(
        context,
        world,
        Prepared {
            name: "CPU share sample",
            entry: (spinner, 0),
            owner: None,
            start: None,
        },
    ) else {
        return false;
    };
    sched(&resolved(thread), |sched| sched.sample = Some(index));
    mark_runnable_on(thread, Some(0));
    true
}

fn read_service() -> (u64, u64) {
    let single = SERVICE[0].load(Ordering::Relaxed);
    let branch = SERVICE[1..]
        .iter()
        .map(|sample| sample.load(Ordering::Relaxed))
        .sum();
    (single, branch)
}

pub(crate) fn subtree_service_is_independent_of_population(context: &mut ThreadContext) -> bool {
    const WINDOW_NS: u64 = 120_000_000;
    STOP.store(false, Ordering::Release);
    for sample in &SERVICE {
        sample.store(0, Ordering::Relaxed);
    }
    let Some(root) = world::root() else {
        return false;
    };
    let single = child(context, root, 0);
    let branch = child(context, root, 2);
    let sampled = (|| {
        let single = single?;
        let branch = branch?;
        let first = child(context, branch, 0)?;
        let second = child(context, branch, 0)?;
        for (index, world) in [single, branch, branch, first, second]
            .into_iter()
            .enumerate()
        {
            if !start(context, world, index) {
                return None;
            }
        }
        if !runs_until(2000, || {
            SERVICE
                .iter()
                .all(|sample| sample.load(Ordering::Relaxed) > 0)
        }) {
            return None;
        }
        let (single_start, branch_start) = read_service();
        if !runs_until(2000, || {
            let (single, branch) = read_service();
            (single - single_start) + (branch - branch_start) >= WINDOW_NS
        }) {
            return None;
        }
        let (single_end, branch_end) = read_service();
        Some((single_end - single_start, branch_end - branch_start))
    })();
    STOP.store(true, Ordering::Release);
    let nodes = [single, branch];
    for world in nodes.into_iter().flatten() {
        world::kill(world);
    }
    let completed = (0..100_000).any(|_| {
        yield_now(context);
        nodes
            .into_iter()
            .flatten()
            .all(|world| registry::state(world).is_none())
    });
    let Some((single, branch)) = sampled else {
        return false;
    };
    crate::info!(
        "threads: one thread received {single} ns, four across its sibling subtree received {branch} ns"
    );
    completed && single.saturating_mul(2) > branch && branch.saturating_mul(2) > single
}
