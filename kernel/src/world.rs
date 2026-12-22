pub(crate) mod archive;
mod create;
mod freeze;
mod mapping;
pub(crate) mod recording;
pub(crate) mod registry;
pub(crate) mod snapshot;
pub(crate) mod tally;
mod teardown;

use core::fmt;
use core::ops::Deref;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use entropy::{Local, NotReady};
use handle_space::Mixer;
use world_tree::{Barrier, Budgets, Descendants, Limits, NodeRef, Path, WorldState};
use wost::arch::current::cpu::CounterAccess;
use wost::mm;
use wost::mm::pool::{self, ArenaId, ColourMask, Refused};
use wost::mm::slab::Hold;
use wost::sync::{Leaf, SpinLock};

use crate::arena::Pool;
use crate::channel::Endpoint;
use crate::extension::{Extensions, Policy};
use crate::guest::Guests;
use crate::handle::Table;
use crate::memory::{CodeQuota, MemoryObject};
use crate::process::{Observation, Process, ProcessRef, SpawnRefusal};
use crate::queue::{FileQueue, Queue};
use crate::space::Staged;
use crate::thread::{Thread, ThreadContext};
use crate::{info, random, rank, thread, timepage, warn};

pub(crate) use create::{Refusal, Request, create};
pub(crate) use freeze::{checkpoint, freeze, resume};
pub(crate) use mapping::{MappingGate, MappingPermit};
pub(crate) use recording::Recording;
pub(crate) use teardown::{KillRefusal, inspect, kill, kill_for, metrics, step};

// The kernel keeps 1/32 of each colour for its heap, page tables and threads.
const MARGIN_DIVISOR: u32 = 32;

const ROOT_HANDLES: u32 = 64;

// The root's code quota, from which every other world's is taken.
const CODE_PAGES: u32 = 65536;

const WORDS: usize = pool::capacity().div_ceil(u64::BITS) as usize;

struct WorldKey([u8; 32]);

impl Drop for WorldKey {
    fn drop(&mut self) {
        mm::wipe(&mut self.0);
    }
}

// A `WorldKill` call that completes once the world's frames are credited to its heir.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Killer {
    pub(crate) queue: crate::queue::QueueRef,
    pub(crate) pending: usize,
    pub(crate) id: u64,
}

// A world's clock precision, its access to the counter and the log that serves its time instead of
// the host, fixed when the world is made.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Time {
    pub(crate) precision_ns: u64,
    pub(crate) counter: CounterAccess,
    pub(crate) recording: Option<Recording>,
}

// Children join and leave `descendants` and debit `budgets` only under this lock, and the world
// is published, read unpublished by a dying ancestor and counted into by a spawn only under it.
#[derive(Debug)]
struct Life {
    budgets: Budgets,
    descendants: Descendants<WORDS>,
    spawns: u32,
    barrier: Barrier,
    capturing: bool,
    // A process was once admitted, so the world's policy is fixed.
    started: bool,
}

#[derive(Clone, Copy, Debug)]
struct Donation {
    mask: ColourMask,
    per_colour: u32,
    code_pages: u32,
}

pub(crate) struct World {
    arena: ArenaId,
    key: WorldKey,
    // Keyed from the kernel generator, never from `key`, so the stored key reveals no output.
    stream: SpinLock<rank::Object, Local>,
    counter: CounterAccess,
    recording: Option<Recording>,
    // Written only while nothing else holds the record: before the first process, and once at the end.
    policy: Option<Policy>,
    path: Path,
    donation: Option<Donation>,
    limits: Limits,
    life: SpinLock<rank::Object, Life>,
    mappings: MappingGate,
    resumed: AtomicU64,
    parked: crate::wait::WaitQueue,
    restored: SpinLock<Leaf, Option<snapshot::Observations>>,
    pub(crate) snapshots: Pool<snapshot::Snapshot, 8>,
    pub(crate) logs: recording::LogPool,
    ordinals: AtomicU64,
    spaces: AtomicU64,
    // Endpoints that lost their last reference under a pin, for the reaper to destroy.
    pub(crate) condemned: AtomicU64,
    // Memory objects whose last reference went while another world mapped or held them.
    pub(crate) doomed_memories: AtomicU64,
    // A reaper collection of that chain is queued and has not started.
    pub(crate) memories_queued: AtomicBool,
    // Set once the dying world's objects are mapped in no other world.
    pub(crate) unshared: AtomicBool,
    // Staged spaces whose last reference went while they still held records.
    pub(crate) doomed_spaces: AtomicU64,
    // A reaper collection of that chain is queued and has not started.
    pub(crate) staged_queued: AtomicBool,
    pub(crate) code: CodeQuota,
    pub(crate) tables: TablePool,
    pub(crate) queues: QueuePool,
    pub(crate) files: FileQueue,
    pub(crate) endpoints: EndpointPool,
    pub(crate) processes: ProcessPool,
    pub(crate) threads: ThreadPool,
    pub(crate) members: thread::MemberList,
    pub(crate) observations: ObservationPool,
    pub(crate) memories: MemoryPool,
    pub(crate) staged: StagedPool,
    pub(crate) guests: Guests,
    pub(crate) extensions: Extensions,
}

pub(crate) type TablePool = Pool<Table, 16>;
pub(crate) type QueuePool = Pool<Queue, 1>;
pub(crate) type EndpointPool = Pool<Endpoint, 4>;
pub(crate) type ProcessPool = Pool<Process, 4>;
pub(crate) type ThreadPool = Pool<Thread, 2>;
pub(crate) type ObservationPool =
    Pool<Observation, { if cfg!(feature = "selftest") { 8 } else { 16 } }>;
pub(crate) type MemoryPool = Pool<MemoryObject, 16>;
pub(crate) type StagedPool = Pool<Staged, 4>;

impl World {
    fn new(
        arena: ArenaId,
        time: Time,
        path: Path,
        donation: Option<Donation>,
        limits: Limits,
    ) -> Self {
        Self {
            arena,
            key: WorldKey([0; 32]),
            stream: SpinLock::new(Local::new(mm::wipe)),
            counter: time.counter,
            recording: time.recording,
            policy: None,
            path,
            donation,
            limits,
            life: SpinLock::new(Life {
                budgets: Budgets::new(limits),
                descendants: Descendants::empty(),
                spawns: 0,
                barrier: Barrier::Gathering(0),
                capturing: false,
                started: false,
            }),
            mappings: MappingGate::new(),
            resumed: AtomicU64::new(0),
            parked: crate::wait::WaitQueue::new(),
            restored: SpinLock::new(None),
            snapshots: Pool::new(),
            logs: Pool::new(),
            ordinals: AtomicU64::new(0),
            spaces: AtomicU64::new(0),
            condemned: AtomicU64::new(crate::channel::NO_ENDPOINT),
            doomed_memories: AtomicU64::new(crate::memory::NO_OBJECT),
            memories_queued: AtomicBool::new(false),
            unshared: AtomicBool::new(false),
            doomed_spaces: AtomicU64::new(crate::space::staged::NO_SPACE),
            staged_queued: AtomicBool::new(false),
            code: CodeQuota::new(donation.map_or(CODE_PAGES, |grant| grant.code_pages)),
            tables: Pool::new(),
            queues: Pool::new(),
            files: FileQueue::new(),
            endpoints: Pool::new(),
            processes: Pool::new(),
            threads: Pool::new(),
            members: SpinLock::new(thread::Members::EMPTY),
            observations: Pool::new(),
            memories: Pool::new(),
            staged: Pool::new(),
            guests: Guests::new(),
            extensions: Extensions::new(),
        }
    }

    pub(crate) const fn scheduler_path(&self) -> Path {
        self.path
    }

    pub(crate) const fn arena(&self) -> ArenaId {
        self.arena
    }

    pub(crate) fn colours(&self) -> ColourMask {
        self.donation
            .map_or_else(pool::full_mask, |grant| grant.mask)
    }

    pub(crate) const fn node(&self) -> NodeRef {
        NodeRef {
            node: self.arena.index(),
            generation: self.arena.generation(),
        }
    }

    pub(crate) fn mapping_read(&self, context: &mut ThreadContext) -> Option<MappingPermit<'_>> {
        self.mappings.read(context, self.node())
    }

    pub(crate) fn mapping_write(&self, context: &mut ThreadContext) -> Option<MappingPermit<'_>> {
        self.mappings.write(context, self.node())
    }

    // This world or one of its descendants, which a handle into this world may name.
    pub(crate) fn governs(&self, node: NodeRef) -> bool {
        if node == self.node() {
            return true;
        }
        let life = self.life.lock_leaf();
        life.descendants.contains(node.node)
            && registry::state(node).is_some()
            && matches!(
                registry::state(self.node()),
                Some(WorldState::Live | WorldState::Dying)
            )
    }

    pub(crate) const fn handles(&self) -> u32 {
        self.limits.handles
    }

    pub(crate) const fn counter(&self) -> CounterAccess {
        self.counter
    }

    pub(crate) const fn recording(&self) -> Option<Recording> {
        self.recording
    }

    pub(crate) const fn policy(&self) -> Option<&Policy> {
        self.policy.as_ref()
    }

    // One thread against what the world kept of its threads limit; `false` past it.
    pub(crate) fn debit_thread(&self) -> bool {
        let mut life = self.life.lock_leaf();
        if !life.barrier.admits() {
            return false;
        }
        match life.budgets.debit_threads(1) {
            Ok(budgets) => {
                life.budgets = budgets;
                true
            }
            Err(_) => false,
        }
    }

    pub(crate) fn credit_thread(&self) {
        let mut life = self.life.lock_leaf();
        match life.budgets.credit_threads(1) {
            Ok(budgets) => life.budgets = budgets,
            Err(refusal) => panic!("a released thread was never debited: {refusal}"),
        }
    }

    // The key that made each output is replaced before the output returns.
    pub(crate) fn fill_random(
        &self,
        context: &mut ThreadContext,
        out: &mut [u8],
    ) -> Result<(), NotReady> {
        random::fill_stream(&mut self.stream.lock(context), out)
    }

    // Every object page goes back to the arena, before the record drops in its slot; a live object
    // here outlived each of its holders.
    fn release(&self) {
        let restored = self.restored.lock_leaf().take();
        drop(restored);
        self.snapshots.close();
        self.logs.close();
        self.tables.close();
        self.queues.close();
        self.files.assert_empty();
        self.endpoints.close();
        self.processes.close();
        self.observations.close();
        self.memories.close();
        self.staged.close();
        self.guests.close();
        self.extensions.close();
        self.threads.close();
    }

    // Derived once per process from the world key and the process's ordinal, then stored.
    pub(crate) fn mixer(&self) -> Mixer {
        let ordinal = self.ordinals.fetch_add(1, Ordering::Relaxed);
        let [a, b, c, d, e, f, g, h, ..] =
            entropy::derive(&self.key.0, b"handle", ordinal, mm::wipe);
        Mixer::from_derived([a, b, c, d, e, f, g, h])
    }

    // Derived once per address space from the world key and the space's ordinal, then stored.
    pub(crate) fn placement_seed(&self) -> [u8; 32] {
        let ordinal = self.spaces.fetch_add(1, Ordering::Relaxed);
        entropy::derive(&self.key.0, b"space", ordinal, mm::wipe)
    }

    pub(crate) fn directory_tag(&self, scope: (u8, u64), cursor: &[u8; 16]) -> [u8; 16] {
        let mut domain = [0; 25];
        domain[..8].copy_from_slice(b"dir-page");
        domain[8] = scope.0;
        domain[9..].copy_from_slice(cursor);
        let digest = entropy::derive(&self.key.0, &domain, scope.1, mm::wipe);
        let mut tag = [0; 16];
        tag.copy_from_slice(&digest[..16]);
        tag
    }
}

// A spawn into a world, counted only while it is Live, so its teardown's Quiesce waits for it.
#[derive(Debug)]
pub(crate) struct Spawning {
    world: Hold<World>,
}

pub(crate) fn spawning(node: NodeRef) -> Result<Spawning, SpawnRefusal> {
    let spawning = restoring(node)?;
    if !recording::admits_authority(&spawning) {
        return Err(SpawnRefusal::Denied);
    }
    Ok(spawning)
}

// As `spawning`, for the clone that gives a recorded world its one process or a replay its new peer.
fn restoring(node: NodeRef) -> Result<Spawning, SpawnRefusal> {
    let world = registry::hold(node).ok_or(SpawnRefusal::Dead)?;
    {
        let mut life = world.life.lock_leaf();
        if registry::state(node) != Some(WorldState::Live) {
            return Err(SpawnRefusal::Dead);
        }
        if !life.barrier.admits() {
            return Err(SpawnRefusal::Busy);
        }
        life.spawns += 1;
        life.started = true;
    }
    Ok(Spawning { world })
}

impl Deref for Spawning {
    type Target = World;

    fn deref(&self) -> &World {
        &self.world
    }
}

impl Drop for Spawning {
    fn drop(&mut self) {
        self.world.life.lock_leaf().spawns -= 1;
    }
}

static ROOT: SpinLock<Leaf, Option<NodeRef>> = SpinLock::new(None);

pub(crate) fn root() -> Option<NodeRef> {
    *ROOT.lock_leaf()
}

// A thread of a dying world never returns to ring 3, so its process ends killed; nor does a
// thread of a process another of its threads ended.
pub(crate) fn current_is_dying() -> bool {
    thread::current_process().is_some_and(ProcessRef::is_dying)
}

// The key never reaches a log.
impl fmt::Debug for World {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("World")
            .field("arena", &self.arena)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RootRefusal {
    Randomness(NotReady),
    Arena(Refused),
}

impl fmt::Display for RootRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Randomness(reason) => write!(formatter, "no world key: {reason}"),
            Self::Arena(reason) => write!(formatter, "no root arena: {reason}"),
        }
    }
}

impl core::error::Error for RootRefusal {}

fn create_root(context: &mut ThreadContext) -> Result<NodeRef, RootRefusal> {
    let mut key = WorldKey([0; 32]);
    random::fill(&mut key.0).map_err(RootRefusal::Randomness)?;
    let arena = pool::reserve_root(context, MARGIN_DIVISOR).map_err(RootRefusal::Arena)?;
    let limits = Limits {
        descendants: pool::capacity() - 1,
        threads: u32::MAX,
        handles: ROOT_HANDLES,
    };
    // Only the root is given the raw time right; every other world inherits it from a holder.
    let time = Time {
        precision_ns: timepage::PRECISION_NS,
        counter: CounterAccess::Raw,
        recording: None,
    };
    let root = registry::prepare(context, arena, &key, Path::ROOT, None, limits, time)
        .map_err(RootRefusal::Arena)?;
    let published = registry::publish(root);
    assert!(
        published,
        "the root world has no ancestor to refuse its publication"
    );
    *ROOT.lock_leaf() = Some(root);
    Ok(root)
}

pub(crate) fn start_root(context: &mut ThreadContext) {
    let root = match create_root(context) {
        Ok(root) => root,
        Err(reason) => {
            warn!("world: no root world: {reason}");
            return;
        }
    };
    let Some(usage) = registry::hold(root).and_then(|record| pool::usage(record.arena)) else {
        panic!(
            "the root world {} did not resolve after its publication",
            root.node
        );
    };
    info!(
        "world: root world {} reserves {} frames, its record and time page use {}",
        root.node,
        usage.reserved(),
        usage.used()
    );
    info!(
        "time: world clock page v{}, world time from 0 in steps of {} ns",
        native_abi::timepage::VERSION,
        timepage::PRECISION_NS
    );
}
