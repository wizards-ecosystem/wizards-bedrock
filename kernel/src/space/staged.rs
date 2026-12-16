use core::sync::atomic::Ordering;

use world_tree::{NodeRef, Progress};
use wost::arch::current::paging::AddressSpace;
use wost::mm::pool::{self as frames, Refused};
use wost::mm::slab::{Refusal, Released, Removal};
use wost::sync::{Leaf, SpinLock};

use super::Space;
use crate::arena::Local;
use crate::interrupts::UserIsolation;
use crate::thread::ThreadContext;
use crate::warn;
use crate::world::{MappingPermit, StagedPool, World, registry};

// A world's chain of staged spaces left for the reaper, empty.
pub(crate) const NO_SPACE: u64 = u64::MAX;

// A space a program builds for a process it will spawn, bound to nothing; it leaves for one
// operation at a time, and for good to a process or a teardown.
#[derive(Debug)]
pub(crate) struct Staged {
    owner: NodeRef,
    seat: SpinLock<Leaf, Seat>,
}

#[derive(Debug)]
struct Seat {
    space: Option<Space>,
    // An operation has the space and puts it back.
    out: bool,
    // The next staged space on its world's chain for the reaper.
    doomed: Option<Local<Staged>>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Absent {
    // Another operation has the space.
    Busy,
    // The space went to a process or was cleared.
    Gone,
}

impl Staged {
    // The space leaves for one operation, so no lock is held while it maps or waits.
    pub(crate) fn with_space<R>(
        &self,
        context: &mut ThreadContext,
        permit: &MappingPermit<'_>,
        operate: impl FnOnce(&mut ThreadContext, &mut Space) -> R,
    ) -> Result<R, Absent> {
        let mut space = self.take(permit)?;
        let result = operate(context, &mut space);
        self.put_back(permit, space);
        Ok(result)
    }

    // Out until `put_back`, or gone for good once `spent`.
    pub(crate) fn take(&self, permit: &MappingPermit<'_>) -> Result<Space, Absent> {
        assert!(
            permit.belongs_to(self.owner),
            "a staged space left under a foreign permit"
        );
        let mut seat = self.seat.lock_leaf();
        if seat.out {
            return Err(Absent::Busy);
        }
        let space = seat.space.take().ok_or(Absent::Gone)?;
        seat.out = true;
        Ok(space)
    }

    pub(crate) fn put_back(&self, permit: &MappingPermit<'_>, space: Space) {
        assert!(
            permit.belongs_to(self.owner),
            "a staged space returned under a foreign permit"
        );
        let mut seat = self.seat.lock_leaf();
        assert!(
            seat.out && seat.space.is_none(),
            "a staged space came back to a seat it never left"
        );
        seat.space = Some(space);
        seat.out = false;
    }

    // The space taken out now belongs to a process.
    pub(crate) fn spent(&self, permit: &MappingPermit<'_>) {
        assert!(
            permit.belongs_to(self.owner),
            "a staged space was spent under a foreign permit"
        );
        let mut seat = self.seat.lock_leaf();
        assert!(seat.out, "a staged space was spent without being taken");
        seat.out = false;
    }

    fn is_empty(&self) -> bool {
        let seat = self.seat.lock_leaf();
        seat.space.is_none() && !seat.out
    }
}

// The tables a staged space starts with and its record page, beside its pool slot.
pub(crate) fn frames_for() -> Option<u32> {
    StagedPool::frames_for(1)?
        .checked_add(Space::frames_for())?
        .checked_add(AddressSpace::user_root_tables(isolated())?)
}

pub(crate) fn isolated() -> bool {
    crate::interrupts::user_isolation() == UserIsolation::Paired
}

// An empty space in the world's arena, its placements seeded from the world's key.
pub(crate) fn create(context: &mut ThreadContext, world: &World) -> Result<Local<Staged>, Refused> {
    let _permit = world.mapping_read(context).ok_or(Refused::Stale)?;
    let wanted = frames_for().ok_or(Refused::NoMemory)?;
    let mut earmark = frames::earmark(context, world.arena(), wanted)?;
    let address = if isolated() {
        AddressSpace::for_user_isolated(&mut earmark)
    } else {
        AddressSpace::for_user(&mut earmark)
    }
    .map_err(|_| Refused::NoMemory)?;
    let space = Space::new(address, world.placement_seed(), &mut earmark);
    Ok(world.staged.insert(&mut earmark, || Staged {
        owner: world.node(),
        seat: SpinLock::new(Seat {
            space: Some(space),
            out: false,
            doomed: None,
        }),
    }))
}

// Outside any pin or lock. A space already spent or cleared ends here; one still holding records
// goes to the reaper, which clears it with interrupts on.
pub(crate) fn release(world: &World, staged: Local<Staged>) {
    if let Ok(Released::NowZero) | Err(Refusal::Condemned) = world.staged.release(staged)
        && !end_empty(world, staged)
    {
        condemn(world, staged);
    }
}

fn end_empty(world: &World, staged: Local<Staged>) -> bool {
    let empty = world
        .staged
        .hold(staged)
        .is_some_and(|held| held.is_empty());
    empty && !matches!(world.staged.remove(staged), Err(Removal::Borrowed))
}

// Only one collection per world waits in the reaper's ring, however often spaces are condemned.
fn condemn(world: &World, staged: Local<Staged>) {
    doom(world, staged);
    if !world.staged_queued.swap(true, Ordering::AcqRel) {
        crate::reaper::submit_spaces(world.node());
    }
}

fn doom(world: &World, staged: Local<Staged>) {
    let Some(held) = world.staged.hold(staged) else {
        panic!("a staged space went before the reaper ended it");
    };
    let mut head = world.doomed_spaces.load(Ordering::Acquire);
    loop {
        held.seat.lock_leaf().doomed = (head != NO_SPACE).then(|| Local::from_bits(head));
        match world.doomed_spaces.compare_exchange(
            head,
            staged.to_bits(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(now) => head = now,
        }
    }
}

// The reaper's step for a world's staged spaces whose last reference went.
pub(crate) fn collect(context: &mut ThreadContext, node: NodeRef) {
    if let Some(world) = registry::hold(node) {
        world.staged_queued.swap(false, Ordering::AcqRel);
        end_doomed(context, &world, condemn);
    }
}

// A space not yet ended goes back on the chain through `again`.
fn end_doomed(context: &mut ThreadContext, world: &World, again: fn(&World, Local<Staged>)) {
    let first = world.doomed_spaces.swap(NO_SPACE, Ordering::AcqRel);
    let mut next = (first != NO_SPACE).then(|| Local::from_bits(first));
    while let Some(staged) = next {
        let Some(held) = world.staged.hold(staged) else {
            panic!("a condemned staged space went before the reaper ended it");
        };
        next = held.seat.lock_leaf().doomed.take();
        let cleared = clear(context, world, &held);
        drop(held);
        if !(cleared && end_empty(world, staged)) {
            again(world, staged);
        }
    }
}

// `false` while the space is out or its tables refused to go back.
fn clear(context: &mut ThreadContext, world: &World, staged: &Staged) -> bool {
    let Some(permit) = world.mapping_read(context) else {
        return false;
    };
    let mut space = match staged.take(&permit) {
        Ok(space) => space,
        Err(Absent::Gone) => return true,
        Err(Absent::Busy) => return false,
    };
    space.clear(context, world);
    match space.address().reclaim(None) {
        Ok(_) => {
            staged.spent(&permit);
            true
        }
        Err(failure) => {
            warn!("space: staged table cleanup refused: {}", failure.reason);
            staged.put_back(&permit, space);
            false
        }
    }
}

// A dying world's staged spaces let their records and tables go once its processes are gone; one
// still named in an inbox then ends empty when that inbox goes.
pub(crate) fn end_all(context: &mut ThreadContext, world: &World) -> Progress {
    end_doomed(context, world, doom);
    let mut cleared = true;
    let mut last = None;
    while let Some(staged) = world.staged.after(last) {
        last = Some(staged);
        if let Some(held) = world.staged.hold(staged) {
            cleared &= clear(context, world, &held);
        }
    }
    if cleared && world.doomed_spaces.load(Ordering::Acquire) == NO_SPACE {
        Progress::Done
    } else {
        Progress::Pending
    }
}
