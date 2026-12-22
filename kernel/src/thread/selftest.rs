use core::cell::Cell;
use core::hint::spin_loop;
use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use world_tree::{Limits, NodeRef};
use wost::arch::current::{cpu::CounterAccess, percpu};

use super::service_trace::{SAMPLE_CPUS, ServiceTrace, View};
use super::{Prepared, QUEUES, ThreadContext, create, mark_runnable_on, sleep_ms, yield_now};
use crate::selftest::runs_until;
use crate::world::{self, Request, Time, registry};
use crate::{info, time, warn};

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
static STARTED: AtomicUsize = AtomicUsize::new(0);

fn spinner(_: &mut ThreadContext, _: usize) {
    STARTED.fetch_add(1, Ordering::Release);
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
                recording: None,
            },
            code_pages: 0,
        },
    )
    .ok()
}

fn start(context: &mut ThreadContext, world: NodeRef, cpu: usize) -> bool {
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
    mark_runnable_on(thread, Some(cpu));
    true
}

fn begin() {
    STOP.store(false, Ordering::Release);
    STARTED.store(0, Ordering::Release);
}

fn finish(context: &mut ThreadContext, worlds: [Option<NodeRef>; 2]) -> bool {
    STOP.store(true, Ordering::Release);
    for world in worlds.into_iter().flatten() {
        world::kill(world);
    }
    (0..100_000).any(|_| {
        yield_now(context);
        worlds
            .into_iter()
            .flatten()
            .all(|world| registry::state(world).is_none())
    })
}

pub(crate) fn subtree_service_is_independent_of_population(context: &mut ThreadContext) -> bool {
    const WINDOW_NS: u64 = 120_000_000;
    begin();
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
        for world in [single, branch, branch, first, second] {
            if !start(context, world, 0) {
                return None;
            }
        }
        if !runs_until(2000, || STARTED.load(Ordering::Acquire) == 5) {
            return None;
        }
        let single_start = super::service_ns(single);
        let branch_start = super::service_ns(branch);
        let service = || {
            (
                super::service_ns(single) - single_start,
                super::service_ns(branch) - branch_start,
            )
        };
        if !runs_until(2000, || {
            let (single, branch) = service();
            single + branch >= WINDOW_NS
        }) {
            return None;
        }
        Some(service())
    })();
    let completed = finish(context, [single, branch]);
    let Some((single, branch)) = sampled else {
        return false;
    };
    info!(
        "threads: one thread received {single} ns, four across its sibling subtree received {branch} ns"
    );
    completed && single.saturating_mul(2) > branch && branch.saturating_mul(2) > single
}

pub(crate) fn report_cross_cpu_service(context: &mut ThreadContext) {
    let mut cpus = [0; SAMPLE_CPUS];
    let count = percpu::online_count();
    if !matches!(count, 2 | 4) {
        return;
    }
    let cpus = &mut cpus[..count];
    for (cpu, (id, _)) in cpus.iter_mut().zip(percpu::online_targets()) {
        *cpu = id;
    }
    let Some(root) = world::root() else {
        return;
    };
    begin();
    let narrow = child(context, root, 0);
    let wide = child(context, root, 2);
    let sample = (|| measure_cross_cpu_service(context, cpus, [narrow?, wide?]))();
    if !finish(context, [narrow, wide]) {
        warn!("threads: cross-CPU service sample worlds did not retire");
    }
    let Some((elapsed, samples)) = sample else {
        warn!("threads: cross-CPU service sample unavailable on {count} processors");
        return;
    };
    let mut narrow_total = 0;
    let mut wide_total = 0;
    for (&cpu, [narrow, wide]) in cpus.iter().zip(samples) {
        narrow_total += narrow;
        wide_total += wide;
        info!("threads: cross-CPU service cpu={cpu} narrow_ns={narrow} wide_ns={wide}");
    }
    info!(
        "threads: cross-CPU service processors={count} elapsed_ns={elapsed} narrow_ns={narrow_total} wide_ns={wide_total}"
    );
    report_open_service(context, root, cpus);
}

fn measure_cross_cpu_service(
    context: &mut ThreadContext,
    cpus: &[usize],
    [narrow, wide]: [NodeRef; 2],
) -> Option<(u64, [[u64; 2]; 4])> {
    const WINDOW_MS: u64 = 250;
    start_cross_cpu_workers(context, cpus, [narrow, wide], 2)?;
    let shared = cpus.len() / 2;
    let snapshot = || {
        let mut samples = [[0; 2]; 4];
        for (sample, &cpu) in samples.iter_mut().zip(cpus) {
            let queue = QUEUES[cpu].lock_ranked();
            *sample = [
                queue.accounts.consumed(narrow),
                queue.accounts.consumed(wide),
            ];
        }
        samples
    };
    let before = snapshot();
    let started = time::now_ns();
    sleep_ms(context, WINDOW_MS);
    let elapsed = time::now_ns().saturating_sub(started);
    if !time::is_calibrated() || elapsed == 0 {
        return None;
    }
    let mut samples = snapshot();
    for ([narrow, wide], [before_narrow, before_wide]) in samples.iter_mut().zip(before) {
        *narrow = narrow.checked_sub(before_narrow)?;
        *wide = wide.checked_sub(before_wide)?;
    }
    let valid = samples[..cpus.len()]
        .iter()
        .enumerate()
        .all(|(index, &[narrow, wide])| {
            (narrow != 0 || wide != 0) && (index < shared || narrow == 0)
        });
    valid.then_some((elapsed, samples))
}

fn start_cross_cpu_workers(
    context: &mut ThreadContext,
    cpus: &[usize],
    [narrow, wide]: [NodeRef; 2],
    solo: usize,
) -> Option<()> {
    let shared = cpus.len() / 2;
    for (index, &cpu) in cpus.iter().enumerate() {
        if index < shared {
            if !start(context, narrow, cpu) || !start(context, wide, cpu) {
                return None;
            }
        } else {
            let descendant = child(context, wide, 0)?;
            for _ in 0..solo {
                if !start(context, descendant, cpu) {
                    return None;
                }
            }
        }
    }
    let workers = shared * (2 + solo);
    runs_until(2000, || STARTED.load(Ordering::Acquire) == workers).then_some(())
}

fn report_open_service(context: &mut ThreadContext, root: NodeRef, cpus: &mut [usize]) {
    let Some(observer) = super::current().map(super::resolved) else {
        return;
    };
    let was_pinned = super::sched(&observer, |state| {
        core::mem::replace(&mut state.pinned, true)
    });
    if let Some(index) = cpus.iter().position(|&cpu| cpu == super::this_processor()) {
        cpus.swap(0, index);
    }
    begin();
    let narrow = child(context, root, 0);
    let wide = child(context, root, 2);
    let sample = (|| {
        let worlds = [narrow?, wide?];
        let trace = ServiceTrace::begin(worlds);
        start_cross_cpu_workers(context, cpus, worlds, 1)?;
        let (start, before) = read_trace(&trace, cpus)?;
        sleep_ms(context, 250);
        let (end, after) = read_trace(&trace, cpus)?;
        Some((end.checked_sub(start)?, before, after))
    })();
    if !finish(context, [narrow, wide]) {
        warn!("threads: open service trace worlds did not retire");
    }
    super::sched(&observer, |state| state.pinned = was_pinned);
    let Some((elapsed, before, after)) = sample else {
        warn!("threads: open service trace unavailable");
        return;
    };
    for ((&cpu, before), after) in cpus.iter().zip(before).zip(after) {
        let closed = subtract(after.closed, before.closed);
        let projected = subtract(after.projected, before.projected);
        let chosen = subtract(after.selected, before.selected);
        info!(
            "threads: open service cpu={cpu} closed_ns={closed:?} projected_ns={projected:?} choices={chosen:?}"
        );
    }
    info!("threads: open service elapsed_ns={elapsed}");
}

fn read_trace(trace: &ServiceTrace, cpus: &[usize]) -> Option<(u64, [View; SAMPLE_CPUS])> {
    let sample = Cell::new(None);
    let _ready = runs_until(500, || {
        sample.set(trace.sample(cpus));
        sample.get().is_some()
    });
    sample.get()
}

fn subtract(end: [u64; 2], start: [u64; 2]) -> Option<[u64; 2]> {
    Some([end[0].checked_sub(start[0])?, end[1].checked_sub(start[1])?])
}
