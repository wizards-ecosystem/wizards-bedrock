use core::sync::atomic::Ordering;

use native_abi::ring::status;
use world_tree::{NodeRef, WorldState};
use wost::mm::pool;
use wost::mm::slab::Blank;
use wost::sync::{Leaf, SpinLock};

use super::{Request, Time, World, registry};
use crate::arena::{Local, Pages, Pool};
use crate::process::{Frozen, Observation, ObservationRef, ProcessRef};
use crate::thread::ThreadContext;

#[derive(Debug)]
struct Slot<T>(Option<T>);

impl<T> Blank for Slot<T> {
    const BLANK: Self = Self(None);
}

#[derive(Debug)]
pub(super) struct Set<T> {
    slots: Pages<Slot<T>>,
    count: u32,
}

impl<T> Set<T> {
    fn new(context: &mut ThreadContext, owner: &World, count: u32) -> Result<Self, u32> {
        let frames = Pages::<Slot<T>>::frames_for(count);
        let mut earmark =
            pool::earmark(context, owner.arena(), frames).map_err(|_| status::NO_MEMORY)?;
        Ok(Self {
            slots: Pages::build(&mut earmark, count),
            count,
        })
    }

    fn slot(&mut self, index: u32) -> Result<&mut Option<T>, u32> {
        Ok(&mut self.slots.get_mut(index).ok_or(status::NOT_FOUND)?.0)
    }
}

impl<T> Drop for Set<T> {
    fn drop(&mut self) {
        for i in 0..self.count {
            if let Some(slot) = self.slots.get_mut(i) {
                drop(slot.0.take());
            }
        }
    }
}

pub(super) type Observations = Set<ObservationRef>;

#[derive(Debug)]
pub(crate) struct Snapshot(SpinLock<Leaf, Option<Image>>);

#[derive(Debug)]
struct Image {
    request: Request,
    elapsed: u64,
    processes: Set<Frozen>,
}

struct Capture<'a>(&'a World);

impl Drop for Capture<'_> {
    fn drop(&mut self) {
        self.0.life.lock_leaf().capturing = false;
    }
}

pub(crate) fn capture(
    context: &mut ThreadContext,
    owner: &World,
    node: NodeRef,
) -> Result<(Local<Snapshot>, u32), u32> {
    let world = registry::hold(node).ok_or(status::DEAD)?;
    if world.path.nearest(0) != Some(owner.node()) || Some(owner.node()) != super::root() {
        return Err(status::DENIED);
    }
    let count = {
        let mut life = world.life.lock_leaf();
        if registry::state(node) != Some(WorldState::Live) {
            return Err(status::DEAD);
        }
        if life.capturing {
            return Err(status::BUSY);
        }
        let count = life.barrier.frozen().ok_or(status::BUSY)?;
        life.capturing = true;
        count
    };
    let _capture = Capture(&world);
    let clock = registry::clock(node).ok_or(status::DEAD)?;
    let usage = pool::usage(world.arena()).ok_or(status::DEAD)?;
    let mut mask = 0;
    let mut per_colour = 0;
    for colour in 0..pool::colours() as usize {
        if world.mask.contains(colour) {
            mask |= 1u64 << colour;
            per_colour = u32::try_from(usage.reserved_in(colour)).map_err(|_| status::LIMIT)?;
        }
    }
    let request = Request {
        mask,
        per_colour,
        limits: world.limits,
        time: Time {
            precision_ns: clock.precision_ns(),
            counter: world.counter(),
        },
    };
    let mut processes = Set::new(context, owner, count)?;
    let mut last = None;
    for index in 0..count {
        let at = world.processes.after(last).ok_or(status::BUSY)?;
        let process = world.processes.hold(at).ok_or(status::BUSY)?;
        *processes.slot(index)? = Some(Frozen::capture(context, owner, &world, &process)?);
        last = Some(at);
    }
    if world.processes.after(last).is_some() || registry::state(node) != Some(WorldState::Live) {
        return Err(status::BUSY);
    }
    let image = Image {
        request,
        elapsed: clock.now_ns(),
        processes,
    };
    let mut earmark =
        Pool::<Snapshot, 8>::earmark(context, owner.arena(), 1).map_err(|_| status::NO_MEMORY)?;
    let snapshot = owner
        .snapshots
        .insert(&mut earmark, || Snapshot(SpinLock::new(Some(image))));
    Ok((snapshot, count))
}

pub(crate) fn release(world: &World, local: Local<Snapshot>) {
    if let Err(reason) = world.snapshots.destroy(local) {
        panic!("a snapshot lost its counted reference: {reason}");
    }
}

pub(crate) fn instantiate(
    context: &mut ThreadContext,
    owner: &World,
    local: Local<Snapshot>,
) -> Result<(NodeRef, u64), u32> {
    owner
        .snapshots
        .acquire(local)
        .map_err(|_| status::BAD_HANDLE)?;
    let result = (|| {
        let snapshot = owner.snapshots.hold(local).ok_or(status::DEAD)?;
        let mut image = snapshot.0.lock_leaf().take().ok_or(status::BUSY)?;
        let result = image.instantiate(context, owner);
        *snapshot.0.lock_leaf() = Some(image);
        result
    })();
    release(owner, local);
    result
}

impl Image {
    fn instantiate(
        &mut self,
        context: &mut ThreadContext,
        owner: &World,
    ) -> Result<(NodeRef, u64), u32> {
        let node =
            super::create(context, owner.node(), self.request).map_err(|reason| match reason {
                super::Refusal::NoMemory => status::NO_MEMORY,
                super::Refusal::Limit => status::LIMIT,
                super::Refusal::Denied => status::DENIED,
                super::Refusal::Dead => status::DEAD,
            })?;
        let identity = (u64::from(node.node) << 32) | u64::from(node.generation);
        if let Err(reason) = self.restore(context, owner, node, identity) {
            super::kill(node);
            return Err(reason);
        }
        Ok((node, identity))
    }

    fn restore(
        &mut self,
        context: &mut ThreadContext,
        owner: &World,
        node: NodeRef,
        identity: u64,
    ) -> Result<(), u32> {
        let world = super::spawning(node).map_err(|_| status::DEAD)?;
        world.restoring.store(true, Ordering::Release);
        let mut observations = Set::new(context, &world, self.processes.count)?;
        registry::clock(node)
            .ok_or(status::DEAD)?
            .inherit(self.elapsed);
        for index in 0..self.processes.count {
            let process = self.processes.slot(index)?.as_mut().ok_or(status::DEAD)?;
            *observations.slot(index)? = Some(process.restore(context, owner, &world, identity)?);
        }
        *world.restored.lock_leaf() = Some(observations);
        world.restoring.store(false, Ordering::Release);
        world.parked.wake_all();
        Ok(())
    }
}

impl World {
    pub(crate) fn await_restore(&self, context: &mut ThreadContext, here: ProcessRef) {
        let ready = || !self.restoring.load(Ordering::Acquire);
        while !ready() && !here.is_dying() {
            self.parked.wait_unless(context, ready);
        }
    }
}

pub(crate) fn observation(
    owner: &World,
    node: NodeRef,
    index: u32,
) -> Result<Local<Observation>, u32> {
    let world = registry::hold(node).ok_or(status::DEAD)?;
    if world.path.nearest(0) != Some(owner.node()) {
        return Err(status::DENIED);
    }
    let local = world
        .restored
        .lock_leaf()
        .as_mut()
        .ok_or(status::DENIED)?
        .slot(index)?
        .as_ref()
        .ok_or(status::NOT_FOUND)?
        .local();
    owner
        .observations
        .acquire(local)
        .map_err(|_| status::DEAD)?;
    Ok(local)
}
