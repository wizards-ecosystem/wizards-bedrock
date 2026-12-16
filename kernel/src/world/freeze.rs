use core::sync::atomic::Ordering;

use native_abi::ring::status;
use world_tree::{Barrier, NodeRef, WorldState};
use wost::arch::current::interrupt::UserRegisters;

use super::registry;
use crate::thread::{self, ThreadContext};

pub(crate) fn checkpoint(
    context: &mut ThreadContext,
    registers: &UserRegisters<'_>,
) -> Result<u64, u32> {
    let here = thread::current_process().ok_or(status::DENIED)?;
    let (world, process) = here.hold().ok_or(status::DEAD)?;
    if Some(here.world()) == super::root() {
        return Err(status::DENIED);
    }
    if !process.park(registers) {
        return Err(status::BUSY);
    }
    let before = {
        let mut life = world.life.lock_leaf();
        if registry::state(here.world()) != Some(WorldState::Live) {
            return Err(status::DEAD);
        }
        life.barrier = life.barrier.arrive().ok_or(status::BUSY)?;
        world.resumed.load(Ordering::Relaxed)
    };
    let resumed = || world.resumed.load(Ordering::Acquire) != before;
    while !resumed() && !here.is_dying() {
        world.parked.wait_unless(context, resumed);
    }
    while world.life.lock_leaf().capturing && !resumed() {
        thread::yield_now(context);
    }
    process.unpark();
    Ok(0)
}

pub(crate) fn freeze(node: NodeRef) -> Result<u32, u32> {
    let world = registry::hold(node).ok_or(status::DEAD)?;
    if thread::has_virtual(&world) {
        return Err(status::BUSY);
    }
    let mut life = world.life.lock_leaf();
    if registry::state(node) != Some(WorldState::Live) {
        return Err(status::DEAD);
    }
    let next = life
        .barrier
        .freeze(life.budgets, life.spawns)
        .ok_or(status::BUSY)?;
    let count = next.frozen().ok_or(status::BUSY)?;
    life.barrier = next;
    Ok(count)
}

pub(crate) fn resume(node: NodeRef) -> Result<u32, u32> {
    let world = registry::hold(node).ok_or(status::DEAD)?;
    let count = {
        let mut life = world.life.lock_leaf();
        if registry::state(node) != Some(WorldState::Live) {
            return Err(status::DEAD);
        }
        if life.capturing {
            return Err(status::BUSY);
        }
        let count = life.barrier.frozen().ok_or(status::BUSY)?;
        life.barrier = Barrier::Gathering(0);
        world.resumed.fetch_add(1, Ordering::Release);
        count
    };
    world.parked.wake_all();
    Ok(count)
}
