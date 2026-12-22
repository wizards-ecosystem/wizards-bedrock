use core::ops::Deref;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use native_abi::ring::status;
use world_tree::{Admission, Limits, MAX_DEPTH, NodeRef, Path, Reclaimed, WorldEvent, WorldState};
use wost::mm::pool::{self, ArenaId, FrameKind, Refused};
use wost::mm::slab::{Hold, Removal};
use wost::sync::{Leaf, PinGuard, SpinLock};

use super::{Donation, Killer, Time, World, WorldKey, tally};
use crate::arena::{Local, Pool};
use crate::extension::Policy;
use crate::rank;
use crate::thread::ThreadContext;
use crate::timepage::WorldClock;

#[cfg(all(feature = "ipc-counted-pins", feature = "ipc-quiescent-pins"))]
compile_error!("an IPC benchmark must select one world pin protocol");

#[cfg(not(any(feature = "ipc-counted-pins", feature = "ipc-quiescent-pins")))]
mod cpu_pins;
#[cfg(not(any(feature = "ipc-counted-pins", feature = "ipc-quiescent-pins")))]
use cpu_pins::Registration;
#[cfg(feature = "ipc-quiescent-pins")]
mod quiescence;
#[cfg(feature = "ipc-quiescent-pins")]
use quiescence::{GracePeriod, Registration};

const CAPACITY: usize = pool::capacity() as usize;

const STATE_SHIFT: u32 = 32;

const PINS: u64 = (1 << STATE_SHIFT) - 1;

// `WorldKill` calls waiting on one world at once; one more is refused `NO_ROOM`.
const KILLERS: usize = 8;

// What a teardown still needs once the record is gone: where the frames go and whose they are.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Remains {
    pub(crate) path: Path,
    pub(crate) arena: ArenaId,
    pub(crate) killers: [Option<Killer>; KILLERS],
}

// One entry per arena node; a world's record is the only object in its node's record pool.
#[derive(Debug)]
struct Entry {
    generation: AtomicU32,
    word: AtomicU64,
    record: AtomicU64,
    records: Pool<World, 1>,
    // Beside the record, since threads and queues of the world name it for as long as they live.
    clock: WorldClock,
    remains: SpinLock<Leaf, Option<Remains>>,
    #[cfg(feature = "ipc-quiescent-pins")]
    grace_period: GracePeriod,
}

impl Entry {
    const fn free() -> Self {
        Self {
            generation: AtomicU32::new(0),
            word: AtomicU64::new(encode(WorldState::Free)),
            record: AtomicU64::new(0),
            records: Pool::new(),
            clock: WorldClock::new(),
            remains: SpinLock::new(None),
            #[cfg(feature = "ipc-quiescent-pins")]
            grace_period: GracePeriod::new(),
        }
    }

    fn state(&self) -> WorldState {
        decode(self.word.load(Ordering::SeqCst))
    }

    fn is(&self, node: NodeRef) -> bool {
        self.generation.load(Ordering::SeqCst) == node.generation
    }

    fn record(&self) -> Local<World> {
        Local::from_bits(self.record.load(Ordering::Relaxed))
    }

    // Moves the state without changing the benchmark's shared count.
    fn turn(&self, from: WorldState, to: WorldState) -> bool {
        self.word
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |word| {
                (decode(word) == from).then_some(word & PINS | encode(to))
            })
            .is_ok()
    }
}

static ENTRIES: [Entry; CAPACITY] = [const { Entry::free() }; CAPACITY];

const fn encode(state: WorldState) -> u64 {
    let bits = match state {
        WorldState::Free => 0,
        WorldState::Live => 1,
        WorldState::Dying => 2,
        WorldState::Closed => 3,
    };
    bits << STATE_SHIFT
}

const fn decode(word: u64) -> WorldState {
    match (word >> STATE_SHIFT) & 0b11 {
        0 => WorldState::Free,
        1 => WorldState::Live,
        2 => WorldState::Dying,
        _ => WorldState::Closed,
    }
}

fn entry(node: NodeRef) -> Option<&'static Entry> {
    ENTRIES.get(node.node as usize)
}

fn entry_of(arena: ArenaId) -> &'static Entry {
    let Some(entry) = ENTRIES.get(arena.index() as usize) else {
        panic!("arena node {} lies outside the registry", arena.index());
    };
    entry
}

// The record lands in the world's own arena while the entry stays Free, so nothing resolves it
// before `publish`.
pub(super) fn prepare(
    context: &mut ThreadContext,
    arena: ArenaId,
    key: &WorldKey,
    path: Path,
    donation: Option<Donation>,
    limits: Limits,
    time: Time,
) -> Result<NodeRef, Refused> {
    let entry = entry_of(arena);
    assert!(
        entry.state().after(WorldEvent::Publish).is_ok(),
        "arena node {} was prepared while its world is not free",
        arena.index()
    );
    let mut earmark = Pool::<World, 1>::earmark(context, arena, 1)?;
    let mut page = pool::earmark(context, arena, 2)?;
    let (Some(frame), Some(home)) = (
        page.take(FrameKind::ArenaData),
        page.take(FrameKind::ArenaObject),
    ) else {
        return Err(Refused::NoMemory);
    };
    entry
        .clock
        .start(time.precision_ns, time.recording.is_some(), frame, home)
        .map_err(|_| Refused::NoMemory)?;
    // Before the record exists, so no name of an earlier world can borrow it.
    entry.generation.store(arena.generation(), Ordering::SeqCst);
    let record = entry.records.insert(&mut earmark, || {
        World::new(arena, time, path, donation, limits)
    });
    // Nothing reads the key before `publish`, so the zero key it replaces is never observed.
    let Some(()) = entry
        .records
        .with_alone(record, |world| world.key.0.copy_from_slice(&key.0))
    else {
        panic!("arena node {} lost the record it just built", arena.index());
    };
    entry.record.store(record.to_bits(), Ordering::Relaxed);
    tally::reset(arena.index());
    *entry.remains.lock_leaf() = Some(Remains {
        path,
        arena,
        killers: [None; KILLERS],
    });
    Ok(NodeRef {
        node: arena.index(),
        generation: arena.generation(),
    })
}

// Only into a world that never had a process, and while nothing else holds its record, so a policy
// is read without a lock and never changes under a derivation. `BUSY` while another operation holds
// the record.
pub(crate) fn police(node: NodeRef, policy: Policy) -> Result<(), u32> {
    let admits = |entry: &Entry| {
        entry.is(node) && matches!(entry.state(), WorldState::Free | WorldState::Live)
    };
    let entry = entry(node)
        .filter(|entry| admits(entry))
        .ok_or(status::DEAD)?;
    let mut offered = Some(policy);
    let mut policed = Err(status::BUSY);
    // A refused policy drops after the pool's lock, since the last one waits for a flush.
    let _ = entry.records.with_alone(entry.record(), |world| {
        policed = if !admits(entry) || world.node() != node {
            Err(status::DEAD)
        } else if world.policy.is_some() || world.life.get_mut().started {
            Err(status::DENIED)
        } else {
            world.policy = offered.take();
            Ok(())
        };
    });
    policed
}

// Takes a gone world's policy out of its record, to drop outside the pool's lock; a record that is
// still borrowed keeps it.
fn unpolice(entry: &Entry) {
    let mut policy = None;
    let _ = entry
        .records
        .with_alone(entry.record(), |world| policy = world.policy.take());
    drop(policy);
}

// Under the world's own life lock, which a dying ancestor's kill takes after it turned Dying, so
// either that kill finds it Live or this finds that ancestor not Live and refuses.
#[must_use = "a refused publish leaves the child for its creation to unwind"]
pub(crate) fn publish(node: NodeRef) -> bool {
    let Some(entry) = entry(node).filter(|entry| entry.is(node)) else {
        panic!(
            "world {} was published after its node was reused",
            node.node
        );
    };
    let Some(world) = entry.records.hold(entry.record()) else {
        panic!("unpublished world {} lost its record", node.node);
    };
    let _life = world.life.lock_leaf();
    let mut states = [WorldState::Free; MAX_DEPTH as usize];
    for (distance, ancestor) in (0..world.path.depth()).zip(&mut states) {
        *ancestor = world
            .path
            .nearest(distance)
            .and_then(state)
            .unwrap_or(WorldState::Free);
    }
    if !world.path.publishes(&states) {
        return false;
    }
    let published = entry.turn(WorldState::Free, WorldState::Live);
    assert!(published, "world {} was published twice", node.node);
    true
}

// Read under the world's life lock by a dying ancestor's kill, so a publish after it sees that
// ancestor Dying; `false` when the world is published or gone, for the caller to kill.
pub(super) fn unpublished(node: NodeRef) -> bool {
    let Some(entry) = entry(node) else {
        return false;
    };
    let Some(world) = entry.records.hold_where(entry.record(), || {
        entry.is(node) && entry.state() == WorldState::Free
    }) else {
        return false;
    };
    let _life = world.life.lock_leaf();
    entry.state() == WorldState::Free
}

// Drops the record of a world that was prepared and never published in its slot and closes its
// record pool; `false` while a dying ancestor's teardown still holds it.
pub(crate) fn withdraw(node: NodeRef) -> bool {
    let Some(entry) =
        entry(node).filter(|entry| entry.is(node) && entry.state() == WorldState::Free)
    else {
        panic!("world {} was withdrawn though it was published", node.node);
    };
    unpolice(entry);
    if let Some(world) = entry.records.hold(entry.record()) {
        if world.policy.is_some() {
            return false;
        }
        world.release();
    }
    match entry.records.destroy_in_place(entry.record()) {
        Ok(true) => {
            entry.records.close();
            entry.clock.stop();
            true
        }
        Err(Removal::Borrowed) => false,
        Ok(false) | Err(Removal::Refused(_)) => {
            panic!(
                "the record of unpublished world {} has another holder",
                node.node
            )
        }
    }
}

// The clock of a world for as long as its node keeps this generation.
pub(crate) fn clock(node: NodeRef) -> Option<&'static WorldClock> {
    entry(node)
        .filter(|entry| entry.is(node))
        .map(|entry| &entry.clock)
}

// The world's own record while it is Live or Dying, checked again once held since nodes are reused.
pub(crate) fn hold(node: NodeRef) -> Option<Hold<World>> {
    let entry = entry(node)?;
    if !entry.is(node) {
        return None;
    }
    let world = entry
        .records
        .hold_where(entry.record(), || entry.state().admits(Admission::Teardown))?;
    (world.node() == node).then_some(world)
}

// Only a candidate unless an ancestor's life lock keeps the member from detaching.
pub(crate) fn occupant(index: usize) -> NodeRef {
    NodeRef {
        node: index as u32,
        generation: ENTRIES[index].generation.load(Ordering::SeqCst),
    }
}

pub(crate) fn state(node: NodeRef) -> Option<WorldState> {
    let entry = entry(node)?;
    let state = entry.state();
    entry.is(node).then_some(state)
}

// Under the world's life lock, so no descendant joins it after this.
pub(super) fn mark_dying(node: NodeRef) -> bool {
    entry(node)
        .is_some_and(|entry| entry.is(node) && entry.turn(WorldState::Live, WorldState::Dying))
}

// Closes the world to new pins and counts the pins or processors still outstanding.
pub(super) fn close(node: NodeRef) -> u64 {
    let Some(entry) = entry(node).filter(|entry| entry.is(node)) else {
        panic!(
            "world {} was closed after its node was reclaimed",
            node.node
        );
    };
    entry.turn(WorldState::Dying, WorldState::Closed);
    #[cfg(not(any(feature = "ipc-counted-pins", feature = "ipc-quiescent-pins")))]
    {
        cpu_pins::count(node)
    }
    #[cfg(feature = "ipc-quiescent-pins")]
    {
        entry.grace_period.pending()
    }
    #[cfg(all(feature = "ipc-counted-pins", not(feature = "ipc-quiescent-pins")))]
    {
        entry.word.load(Ordering::SeqCst) & PINS
    }
}

// `leave` reads a closed world's record held alone, then it drops in its slot; `false` while
// borrowed. `hold` and `unpublished` refuse Closed under the pool lock, after `ClosePins` drains
// admitted pins. The creator's holds touch only Free worlds.
pub(super) fn retire(node: NodeRef, leave: impl FnOnce(&World)) -> bool {
    let Some(entry) =
        entry(node).filter(|entry| entry.is(node) && entry.state() == WorldState::Closed)
    else {
        return false;
    };
    // Before the world leaves its ancestors, one of which owns the policy's code.
    unpolice(entry);
    let world = match entry.records.hold_alone(entry.record()) {
        Ok(world) => world,
        Err(Removal::Borrowed) => return false,
        Err(Removal::Refused(_)) => panic!("closed world {} lost its record", node.node),
    };
    if world.policy.is_some() {
        return false;
    }
    leave(&world);
    world.release();
    drop(world);
    let Ok(true) = entry.records.destroy_in_place(entry.record()) else {
        panic!(
            "the record of closed world {} has another holder",
            node.node
        );
    };
    entry.records.close();
    entry.clock.stop();
    true
}

// Under a pin of the world, so the teardown reads every killer when it reclaims the node.
pub(super) fn enlist(node: NodeRef, killer: Killer) -> bool {
    let Some(entry) = entry(node).filter(|entry| entry.is(node)) else {
        return false;
    };
    let mut remains = entry.remains.lock_leaf();
    let Some(free) = remains
        .as_mut()
        .and_then(|record| record.killers.iter_mut().find(|killer| killer.is_none()))
    else {
        return false;
    };
    *free = Some(killer);
    true
}

// The next generation of the node starts Free; a node at the last generation stays Closed.
pub(super) fn reclaim(node: NodeRef) {
    let Some(entry) = entry(node).filter(|entry| entry.is(node)) else {
        panic!("world {} was reclaimed twice", node.node);
    };
    let Ok(reclaimed) = entry.state().reclaim(node.generation) else {
        panic!("world {} was reclaimed before it closed", node.node);
    };
    #[cfg(feature = "ipc-quiescent-pins")]
    entry.grace_period.clear();
    if let Reclaimed::Free { generation } = reclaimed {
        entry.generation.store(generation, Ordering::SeqCst);
        entry.turn(WorldState::Closed, WorldState::Free);
    }
}

pub(super) fn remains(node: NodeRef) -> Option<Remains> {
    *entry(node)?.remains.lock_leaf()
}

// The record hold drops before the pin registration and the interrupt guard drops last.
pub(crate) struct Pin {
    world: Hold<World>,
    entry: &'static Entry,
    _registration: Registration,
    _guard: PinGuard<rank::Pin>,
}

#[cfg(all(feature = "ipc-counted-pins", not(feature = "ipc-quiescent-pins")))]
struct Registration(&'static Entry);

#[cfg(all(feature = "ipc-counted-pins", not(feature = "ipc-quiescent-pins")))]
impl Registration {
    fn take(entry: &'static Entry, node: NodeRef, admission: Admission) -> Option<Self> {
        entry
            .word
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |word| {
                decode(word).admits(admission).then_some(word + 1)
            })
            .ok()?;
        let published = Self(entry);
        entry.is(node).then_some(published)
    }
}

#[cfg(all(feature = "ipc-counted-pins", not(feature = "ipc-quiescent-pins")))]
impl Drop for Registration {
    fn drop(&mut self) {
        self.0.word.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) fn pin(node: NodeRef, admission: Admission) -> Option<Pin> {
    let guard = PinGuard::take();
    let entry = entry(node)?;
    if !entry.is(node) {
        return None;
    }
    let registration = Registration::take(entry, node, admission)?;
    let world = entry.records.hold(entry.record())?;
    Some(Pin {
        world,
        entry,
        _registration: registration,
        _guard: guard,
    })
}

impl Pin {
    pub(crate) fn state(&self) -> WorldState {
        self.entry.state()
    }
}

impl Deref for Pin {
    type Target = World;

    fn deref(&self) -> &World {
        &self.world
    }
}

impl core::fmt::Debug for Pin {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        formatter
            .debug_struct("Pin")
            .field("world", &*self.world)
            .finish()
    }
}
