#[cfg(feature = "nvme-bench")]
pub(crate) mod bench;

use core::ops::Range;

use native_abi::ring::status;
use world_tree::{NodeRef, WorldState};
use wost::arch::current::percpu;
use wost::mm::slab::Hold;
use wost::sync::ThreadLock;

use crate::arena::Local;
use crate::memory::{DmaLoan, MemoryObject};
use crate::nvme::{self, LANES, Lane};
use crate::process::{Process, ProcessRef};
use crate::world::registry;
use crate::{rank, warn};

static QUEUES: [ThreadLock<rank::Device, Slot>; LANES] = [const {
    ThreadLock::new(Slot {
        generation: 0,
        active: None,
    })
}; LANES];

struct Slot {
    generation: u64,
    active: Option<Lease>,
}

struct Lease {
    owner: NodeRef,
    target: NodeRef,
    process: Option<(ProcessRef, Hold<Process>)>,
    cpu: usize,
    blocks: Range<u64>,
    loan: DmaLoan,
    hardware: Lane,
}

pub(crate) fn attach(
    owner: NodeRef,
    target: NodeRef,
    memory: Local<MemoryObject>,
    index: usize,
    blocks: Range<u64>,
) -> Result<(u64, u64), u32> {
    let mut slot = QUEUES.get(index).ok_or(status::LIMIT)?.lock();
    if slot.active.is_some() {
        return Err(status::BUSY);
    }
    if registry::state(target) != Some(WorldState::Live) {
        return Err(status::DEAD);
    }
    let (cpu, _) = percpu::online_targets()
        .nth(index)
        .ok_or(status::UNAVAILABLE)?;
    let generation = slot.generation.checked_add(1).ok_or(status::LIMIT)?;
    let mut loan = DmaLoan::take(owner, target, memory)?;
    nvme::readmit_for_grant(&blocks).map_err(|_| status::UNAVAILABLE)?;
    let hardware = nvme::open_lane(index, loan.segments(), blocks.clone()).map_err(|reason| {
        warn!("nvme: queue {index} refused: {reason}");
        status::UNAVAILABLE
    })?;
    let bytes = hardware.block_bytes();
    loan.admit();
    slot.active = Some(Lease {
        owner,
        target,
        cpu,
        process: None,
        blocks,
        loan,
        hardware,
    });
    slot.generation = generation;
    Ok((generation, u64::from(bytes)))
}

fn access<T>(
    process: ProcessRef,
    generation: u64,
    index: usize,
    use_lane: impl FnOnce(&mut Lease, usize) -> Result<T, u32>,
) -> Result<T, u32> {
    let mut slot = QUEUES.get(index).ok_or(status::DENIED)?.lock();
    if slot.generation != generation {
        return Err(status::DENIED);
    }
    let lease = slot.active.as_mut().ok_or(status::DENIED)?;
    if process.world() != lease.target {
        return Err(status::DENIED);
    }
    if registry::state(lease.target) != Some(WorldState::Live) {
        return Err(status::DEAD);
    }
    if let Some((bound, running)) = &lease.process {
        if *bound != process {
            return Err(status::DENIED);
        }
        if running.is_ending() {
            return Err(status::DEAD);
        }
        return use_lane(lease, lease.cpu);
    }
    // The exit step withdraws the lease before destroying this process record.
    let (_, running) = process.hold().ok_or(status::DEAD)?;
    if running.is_ending() {
        return Err(status::DEAD);
    }
    let value = use_lane(lease, lease.cpu)?;
    lease.process = Some((process, running));
    Ok(value)
}

pub(crate) fn processor(process: ProcessRef, generation: u64, index: usize) -> Result<usize, u32> {
    access(process, generation, index, |_, cpu| Ok(cpu))
}

pub(crate) fn read(
    process: ProcessRef,
    generation: u64,
    index: usize,
    first: u64,
) -> Result<u64, u32> {
    access(process, generation, index, |lease, cpu| {
        if percpu::processor() != cpu
            || first < lease.blocks.start
            || first
                .checked_add(::nvme::READ_BATCH as u64)
                .is_none_or(|end| end > lease.blocks.end)
        {
            return Err(status::DENIED);
        }
        lease.hardware.read_batch(first).map_err(|_| status::IO)?;
        Ok(u64::from(lease.hardware.block_bytes()))
    })
}

pub(crate) fn stop_world(world: NodeRef) {
    stop(|lease| lease.target == world || lease.owner == world);
}

pub(crate) fn stop_process(process: ProcessRef) {
    stop(|lease| {
        lease
            .process
            .as_ref()
            .is_some_and(|(bound, _)| *bound == process)
    });
}

fn stop(matches: impl Fn(&Lease) -> bool) {
    for queue in &QUEUES {
        let mut slot = queue.lock();
        if let Some(mut lease) = slot.active.take_if(|lease| matches(lease))
            && let Err(reason) = lease.hardware.close(lease.loan.segments())
        {
            warn!("nvme: refused to reuse an unretired queue: {reason}");
        }
    }
}
