// Every entry is copied out once and only the copy is validated; the page is never re-read.

use core::num::NonZeroU64;
use core::sync::atomic::{AtomicUsize, Ordering};

use channel_state::CallEvent;
use native_abi::limits::BUFFERS;
use native_abi::replay::{self as format, Kind};
use native_abi::ring::{
    COMPLETIONS, Completion, DATA_BYTES, Opcode, SUBMISSIONS, Submission, flags, header, status,
};
use native_abi::{Rights, message};
use ring_proto::{Capacity, Queues, SharedLayout};
use world_tree::NodeRef;
use wost::mm::pool::{ArenaFrame, Earmark, FrameKind};
use wost::mm::slab::{Hold, Refusal, Removal};
use wost::mm::{SharedBytes, SharedFrame, SharedRing};
use wost::sync::{Leaf, SpinLock};

use crate::arena::Local;
use crate::channel::Endpoint;
use crate::guest;
use crate::handle::{HandleError, Table, TableRef};
use crate::memory::MemoryObject;
use crate::object::ObjectRef;
use crate::policy::{self, Allowed, Derivation, Site};
use crate::process::{Observation, ProcessRef, ThreadRefusal};
use crate::thread::{self, Start, ThreadContext};
use crate::timepage::WorldClock;
use crate::wait::WaitQueue;
use crate::world::recording::{self, Inbound, Log, Replaying};
use crate::world::tally::{self, Count};
use crate::world::{QueuePool, Recording, World, registry};

mod call;
mod channel;
mod device;
mod event;
mod extension;
mod log;
mod memory;
mod network;
mod process;
mod replay;
mod ring;
#[cfg(feature = "selftest")]
mod selftest;
mod terminal;
mod trace;
mod virtio;
mod work;
mod world;

#[cfg(feature = "selftest")]
pub(crate) use selftest::TestQueue;

pub(crate) use call::{CallCell, CallSlot, Caller, abandon, close_call, right as reply_right};
pub(crate) use event::raise as raise_event;
use network::Nic;
pub(crate) use network::{
    NetworkQueue, e1000e_exchange, e1000e_notify, e1000e_wait, notify as notify_network,
    wait as wait_network,
};
pub(crate) use ring::RingImage;
use ring::write_u32;
pub(crate) use work::{FileQueue, charge_read, request_reports, start_worker, worker_is_ready};

const INDICES: [usize; 4] = [
    header::SUBMISSION_HEAD,
    header::SUBMISSION_TAIL,
    header::COMPLETION_HEAD,
    header::COMPLETION_TAIL,
];

type RingPages = SharedRing<{ INDICES.len() }>;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Pending {
    // Never reused, so a stale worker cannot act on a reused slot.
    id: u64,
    token: u32,
    kind: PendingKind,
    // A terminal path owns this entry while posting its completion; every other path skips it.
    settling: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PendingKind {
    // The world's time, since a replay that goes on live moves its clock against the host's.
    Timer {
        due_ns: u64,
    },
    FileWork(WorkPhase),
    ReadInput,
    // Ready while the device under this grant has a message no run has taken.
    DeviceMessage {
        generation: u64,
    },
    VirtioBlockInterrupt {
        generation: u64,
        shard: usize,
        cpu: usize,
        after: u64,
        deadline_ns: u64,
    },
    // Ready once the interrupt sequence of the pair, counted for `cpu`, differs.
    NetworkInterrupt {
        queue: NetworkQueue,
        cpu: usize,
        after: u64,
    },
    // Ready once the process's own event count differs.
    EventRead {
        after: u64,
    },
    // Ready once the log moved past the position its reader last saw, or ended.
    LogAdvance {
        log: Local<Log>,
        after: u64,
        ready: bool,
    },
    // Ends when the world's teardown credits its frames; a cancel ends only the wait.
    Kill,
    // Armed on its endpoint until a write readies it; served at the next ring wait.
    ChannelRead {
        handle: u64,
        buffer: u32,
        at: u64,
        endpoint: Local<Endpoint>,
        ready: bool,
    },
    // Its outcome is in the cell of the same index; ready once the peer reached one.
    ChannelCall {
        deadline_ns: u64,
        ready: bool,
    },
    // Registered in the observation until the process ends; a cancel gives the slot back.
    Wait {
        observation: Local<Observation>,
    },
}

impl PendingKind {
    const fn is_cancellable(self) -> bool {
        matches!(
            self,
            Self::Timer { .. }
                | Self::Kill
                | Self::ChannelRead { .. }
                | Self::ChannelCall { .. }
                | Self::Wait { .. }
                | Self::ReadInput
                | Self::DeviceMessage { .. }
                | Self::VirtioBlockInterrupt { .. }
                | Self::NetworkInterrupt { .. }
                | Self::EventRead { .. }
                | Self::LogAdvance { .. }
        ) || self.is_queued_work()
    }

    const fn is_queued_work(self) -> bool {
        matches!(self, Self::FileWork(WorkPhase::Queued))
    }

    // Host time, the clock the scheduler wakes on.
    fn deadline(self, clock: &WorldClock) -> Option<u64> {
        match self {
            Self::Timer { due_ns } => Some(clock.to_host_ns(due_ns)),
            Self::VirtioBlockInterrupt { deadline_ns, .. } => Some(deadline_ns),
            Self::ChannelCall { deadline_ns, .. } if deadline_ns != call::NEVER => {
                Some(deadline_ns)
            }
            Self::FileWork(_)
            | Self::ReadInput
            | Self::DeviceMessage { .. }
            | Self::NetworkInterrupt { .. }
            | Self::EventRead { .. }
            | Self::LogAdvance { .. }
            | Self::Kill
            | Self::ChannelRead { .. }
            | Self::ChannelCall { .. }
            | Self::Wait { .. } => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum WorkPhase {
    Queued,
    Running,
}

#[derive(Debug)]
struct PendingTable {
    slots: [Option<Pending>; SUBMISSIONS as usize],
    next_id: Option<NonZeroU64>,
}

impl PendingTable {
    const fn new() -> Self {
        Self {
            slots: [None; SUBMISSIONS as usize],
            next_id: Some(NonZeroU64::MIN),
        }
    }

    fn insert(&mut self, token: u32, kind: PendingKind) -> Option<(usize, Pending)> {
        let index = self.slots.iter().position(Option::is_none)?;
        let id = self.next_id?;
        self.next_id = id.get().checked_add(1).and_then(NonZeroU64::new);
        let entry = Pending {
            id: id.get(),
            token,
            kind,
            settling: false,
        };
        self.slots[index] = Some(entry);
        Some((index, entry))
    }
}

#[derive(Debug)]
pub(crate) struct SharedQueue {
    pages: RingPages,
    data: SharedBytes,
    protocol: Queues,
}

#[derive(Debug)]
pub(crate) struct Queue {
    ring: SpinLock<Leaf, SharedQueue>,
    waiters: WaitQueue,
    pending: SpinLock<Leaf, PendingTable>,
    // Kernel-owned, so ring 3 cannot forge the edge a waiter samples before it sleeps.
    served: AtomicUsize,
    // Bumped by each write that readies a read here, so a sleeping waiter sees it.
    readied: AtomicUsize,
    // Its own world, whose clock is resolved by generation at each use.
    world: NodeRef,
    recording: Option<Recording>,
    // One call cell and its prepaid staging per pending slot.
    calls: [CallSlot; SUBMISSIONS as usize],
    // Buffers 1 to 15: shareable objects of this world, each held with a writer until the process
    // ends, so a buffer a call was admitted against is still there when its reply lands.
    buffers: SpinLock<Leaf, [Option<Local<MemoryObject>>; REGISTERED]>,
}

const REGISTERED: usize = BUFFERS as usize - 1;

// Where a descriptor lives: buffer 0, the data page, or an object registered at 1 to 15.
pub(super) enum Buffer<'queue> {
    Data(&'queue Queue),
    Object(Hold<MemoryObject>),
}

impl Buffer<'_> {
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Data(_) => DATA_BYTES,
            Self::Object(object) => usize::try_from(object.bytes()).unwrap_or(usize::MAX),
        }
    }

    pub(super) fn read(&self, at: usize, into: &mut [u8]) -> bool {
        match self {
            Self::Data(queue) => queue.ring.lock_leaf().data.read_at(at, into),
            Self::Object(object) => object.read(at as u64, into),
        }
    }

    pub(super) fn write(&self, at: usize, bytes: &[u8]) -> bool {
        match self {
            Self::Data(queue) => queue.write_data(at, bytes),
            Self::Object(object) => object.write(at as u64, bytes),
        }
    }
}

// The largest `Random` draw held on the stack at once.
const RANDOM_CHUNK: usize = format::RANDOM_BYTES;

// Names a queue by its world and its place in that world's arena.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct QueueRef {
    world: NodeRef,
    queue: Local<Queue>,
}

impl QueueRef {
    // The ring page and buffer 0, one data frame and one object frame for its holders each, beside
    // the queue object.
    pub(crate) fn frames_for() -> Option<u32> {
        QueuePool::frames_for(1)?.checked_add(4)
    }

    pub(crate) fn create(
        earmark: &mut Earmark,
        world_ref: NodeRef,
        world: &World,
        ring: SharedQueue,
    ) -> Self {
        let queue = world
            .queues
            .insert(earmark, || Queue::new(world_ref, world.recording(), ring));
        Self {
            world: world_ref,
            queue,
        }
    }

    pub(crate) fn hold(self) -> Option<Hold<Queue>> {
        registry::hold(self.world)?.queues.hold(self.queue)
    }

    pub(crate) fn signal_device_completion(self) {
        if let Some(queue) = self.hold() {
            queue.readied.fetch_add(1, Ordering::Release);
            queue.waiters.wake_from_outside();
        }
    }

    // The world teardown's answer to a `WorldKill`; an entry cancelled since is skipped by its id.
    pub(crate) fn complete_kill(self, pending: usize, id: u64) {
        let Some(queue) = self.hold() else {
            return;
        };
        let Some((index, entry)) =
            queue.begin_settlement(|entry| entry.id == id && entry.kind == PendingKind::Kill)
        else {
            return;
        };
        assert!(index == pending, "a kill's pending entry moved");
        queue.settle_pending(index, entry, status::OK, 0);
        queue.served.fetch_add(1, Ordering::Release);
        queue.waiters.wake_from_outside();
    }

    // The process's reference goes; `false` while a hold still borrows the queue.
    pub(crate) fn destroy(self) -> bool {
        registry::hold(self.world).is_none_or(|world| {
            matches!(
                world.queues.destroy(self.queue),
                Ok(_) | Err(Removal::Refused(Refusal::Stale))
            )
        })
    }
}

impl SharedQueue {
    pub(crate) fn new(earmark: &mut Earmark) -> Option<Self> {
        let submission = Capacity::new(SUBMISSIONS).ok()?;
        let completion = Capacity::new(COMPLETIONS).ok()?;
        let protocol = Queues::new(submission, completion).ok()?;
        let ring = earmark.take(FrameKind::ArenaData)?;
        let data = earmark.take(FrameKind::ArenaData)?;
        Self::from_frames(earmark, ring, data, protocol)
    }

    fn from_frames(
        earmark: &mut Earmark,
        ring: ArenaFrame,
        data: ArenaFrame,
        protocol: Queues,
    ) -> Option<Self> {
        let ring_home = earmark.take(FrameKind::ArenaObject)?;
        let data_home = earmark.take(FrameKind::ArenaObject)?;
        // Shared, so a space mapping them keeps them until its leaves are gone.
        let layout = SharedLayout::new(native_abi::ring::BYTES, INDICES).ok()?;
        let mut shared = ring.share(ring_home).into_ring(layout).ok()?;

        // Written before the pages are ever mapped, so no program sees a ring it cannot read.
        write_u32(&mut shared, header::VERSION, native_abi::ring::VERSION);
        write_u32(&mut shared, header::SUBMISSIONS, SUBMISSIONS);
        write_u32(&mut shared, header::COMPLETIONS, COMPLETIONS);

        Some(Self {
            pages: shared,
            data: data.share(data_home).into_bytes(),
            protocol,
        })
    }

    // The ring page and buffer 0, for the space that maps them.
    pub(crate) fn frames(&self) -> (SharedFrame, SharedFrame) {
        (self.pages.frame(), self.data.frame())
    }
}

impl Queue {
    fn new(world: NodeRef, recording: Option<Recording>, ring: SharedQueue) -> Self {
        Self {
            ring: SpinLock::new(ring),
            waiters: WaitQueue::new(),
            pending: SpinLock::new(PendingTable::new()),
            served: AtomicUsize::new(0),
            readied: AtomicUsize::new(0),
            world,
            recording,
            calls: core::array::from_fn(|_| CallSlot::new()),
            buffers: SpinLock::new([None; REGISTERED]),
        }
    }

    pub(super) fn buffer(&self, index: u32) -> Option<Buffer<'_>> {
        if index == 0 {
            return Some(Buffer::Data(self));
        }
        let slot = usize::try_from(index).ok()?.checked_sub(1)?;
        let local = (*self.buffers.lock_leaf().get(slot)?)?;
        registry::hold(self.world)?
            .memories
            .hold(local)
            .map(Buffer::Object)
    }

    // `false` when the index is out of range or already registered.
    fn register(&self, index: u64, local: Local<MemoryObject>) -> bool {
        let Some(slot) = usize::try_from(index)
            .ok()
            .and_then(|index| index.checked_sub(1))
        else {
            return false;
        };
        match self.buffers.lock_leaf().get_mut(slot) {
            Some(free @ None) => {
                *free = Some(local);
                true
            }
            _ => false,
        }
    }

    // The process's teardown, once nothing can copy into a buffer any more.
    pub(crate) fn unregister(&self, world: &World) {
        for slot in 0..REGISTERED {
            let Some(local) = self.buffers.lock_leaf()[slot].take() else {
                continue;
            };
            crate::memory::unpin(world, local);
        }
    }

    // A queue is destroyed before its world's record, so its node keeps the generation it names.
    fn clock(&self) -> &'static WorldClock {
        registry::clock(self.world)
            .unwrap_or_else(|| panic!("a queue outlived the generation of its world's node"))
    }

    pub(crate) fn decision_ns(&self) -> u64 {
        self.clock().decision_ns()
    }

    pub(crate) fn serve(
        &self,
        context: &mut ThreadContext,
        here: QueueRef,
        table: TableRef,
    ) -> usize {
        let Some((world, held)) = table.hold() else {
            return 0;
        };
        // Read once per call: a tail rewritten mid-service changes only the next call.
        let submission_tail = self.submission_tail();
        let mut served = 0;

        while let Some(submission) = self.take(submission_tail) {
            tally::add(self.world, Count::Operations, 1);
            let process = Process {
                context: &mut *context,
                world: &world,
                table: &held,
                table_ref: table,
                here,
            };
            let completion = match self.replay().and_then(Replaying::withheld) {
                Some(code) => Some(refuse(submission.token, code)),
                None => self.admit(process, submission),
            };
            let Some(completion) = completion else {
                if let Some(recording) = self.recording {
                    recording.record(Kind::Pending, &[], None);
                }
                // Its entry is in place, so a thread already asleep here scans again: the entry may
                // be ready, or due before anything that thread saw.
                self.readied.fetch_add(1, Ordering::Release);
                self.waiters.wake_from_outside();
                continue;
            };
            let read_at = (submission.opcode == Opcode::ChannelRead).then_some(submission.at);
            self.answer(completion, 0, read_at);
            served += 1;
        }

        if served > 0 {
            self.served.fetch_add(served, Ordering::Release);
            self.waiters.wake_all();
        }
        served
    }

    // The one way a completion reaches ring 3, behind its record in a recorded world. `slot` is
    // the pending slot it came from, counted from 1, or 0, and `read_at` is where a channel read left
    // its message.
    fn answer(&self, completion: Completion, slot: u32, read_at: Option<u64>) {
        if let Some(recording) = self.recording {
            let inbound = read_at
                .filter(|_| completion.status == status::OK)
                .and_then(|at| self.inbound(0, at, completion.value));
            let payload = format::completion(completion, slot);
            recording.record(Kind::Completion, &payload, inbound);
        }
        self.post(completion);
    }

    // `None` for a descriptor the kernel could not have written.
    fn inbound(&self, buffer: u64, at: u64, message: u64) -> Option<Inbound<'_>> {
        let header = usize::try_from(at).ok().filter(|_| buffer == 0)?;
        let message = usize::try_from(message).ok()?;
        let end = match message {
            0 => header.checked_add(format::INBOUND_HEADER)?,
            _ => header
                .checked_add(message::BYTES_AT)?
                .checked_add(message)?,
        };
        (end <= DATA_BYTES).then_some(Inbound {
            queue: self,
            header,
            message,
        })
    }

    // The record of a call that answers through its descriptor, which carries the message's size.
    pub(crate) fn exchanged(&self, exchange: Exchange, answer: u64) -> Option<Inbound<'_>> {
        let header = self.inbound(exchange.buffer, exchange.at, 0)?;
        if answer != u64::from(status::OK) {
            return Some(header);
        }
        let mut length = [0; 4];
        if !self.read_buffer(header.header + message::BYTES, &mut length) {
            return None;
        }
        let message = u64::from(u32::from_le_bytes(length));
        self.inbound(exchange.buffer, exchange.at, message)
    }

    // After a wait, before anything it may have changed is looked at.
    fn turn(&self, context: &mut ThreadContext) {
        if let Some(recording) = self.recording {
            recording.turn(context, self.clock());
        }
    }

    pub(crate) fn served_count(&self) -> usize {
        self.served.load(Ordering::Acquire)
    }

    fn completion_tail(&self) -> u32 {
        self.ring.lock_leaf().protocol.completions().tail()
    }

    fn admit(&self, process: Process<'_, '_>, submission: Submission) -> Option<Completion> {
        let token = submission.token;
        let Some(used) = Fields::of(submission.opcode) else {
            return Some(refuse(token, status::UNKNOWN_OPCODE));
        };
        if !used.admit(&submission) {
            return Some(refuse(token, status::DENIED));
        }
        if self.recording.is_some() && !recording::admits_operation(&submission) {
            return Some(refuse(token, status::DENIED));
        }
        if matches!(submission.opcode, Opcode::ChannelWrite | Opcode::Close) && !self.may_send() {
            return Some(refuse(token, status::CANCELLED));
        }
        Some(match submission.opcode {
            Opcode::Echo => answer(token, submission.argument),
            Opcode::Uptime => answer(token, self.clock().now_ns()),
            Opcode::Duplicate => Self::duplicate(process, submission),
            Opcode::Close => Self::close(process, submission),
            Opcode::BufferRegister => memory::register(self, process, submission),
            Opcode::Timer => {
                if !crate::time::is_calibrated() {
                    return Some(refuse(token, status::UNAVAILABLE));
                }
                if self.defer(submission).is_some() {
                    return None;
                }
                refuse(token, status::NO_ROOM)
            }
            Opcode::Cancel => self.cancel(process.here, submission),
            Opcode::OpenAt => return self.open_at(process, submission),
            Opcode::Read => return self.read(process, submission),
            Opcode::ReadDirectory => return self.read_directory(process, submission),
            Opcode::ImageOpen => return self.image_open(process, submission),
            Opcode::ImageRead => return self.image_read(process, submission),
            Opcode::WriteConsole => return self.write_console(process, submission),
            Opcode::ReadInput => return self.read_input(process, submission),
            Opcode::Random => self.random(process, submission),
            Opcode::MemoryCreate => memory::create(process, submission),
            Opcode::MemoryCopy => memory::copy(process, submission),
            Opcode::MemorySeal => memory::seal(process, submission),
            Opcode::SpaceCreate => memory::create_space(process, submission),
            Opcode::Reserve => memory::reserve(process, submission),
            Opcode::Map => memory::map(process, submission),
            Opcode::Unmap => memory::unmap(process, submission),
            Opcode::WorldCreate => world::create(self, process, submission),
            Opcode::WorldKill => return world::kill(self, process, submission),
            Opcode::WorldFreeze => world::control(process, submission, crate::world::freeze),
            Opcode::WorldResume => world::control(process, submission, crate::world::resume),
            Opcode::WorldSnapshot
            | Opcode::WorldClone
            | Opcode::WorldSave
            | Opcode::WorldLoad
            | Opcode::WorldImport
            | Opcode::WorldProcess => world::snapshot(process, submission),
            Opcode::WorldExport => world::export(process, submission),
            Opcode::WorldRecord => world::record(process, submission),
            Opcode::LogAdvance => return log::advance(self, process, submission),
            Opcode::LogTakeOver => log::take_over(process, submission),
            Opcode::WorldDiff => world::diff(process, submission),
            Opcode::WorldDigest => world::digest(self, process, submission),
            Opcode::WorldInspect => world::inspect(process, submission),
            Opcode::ProcessSpawn => process::spawn(self, process, submission),
            Opcode::Wait => return process::wait(self, process, submission),
            Opcode::ThreadCreate => Self::create_thread(process, submission),
            Opcode::ChannelCreate => channel::create(process, submission),
            Opcode::ChannelWrite => channel::write(self, process, submission),
            Opcode::ChannelRead => return channel::read(self, process, submission),
            Opcode::ChannelCall => return call::call(self, process, submission),
            Opcode::Reply => call::reply(self, process, submission),
            Opcode::VirtioBlockAttach => {
                virtio::attach(&crate::virtio_pci::driver::BLOCK, process, submission)
            }
            Opcode::VirtioNetworkAttach => {
                virtio::attach(&crate::virtio_pci::driver::NETWORK, process, submission)
            }
            Opcode::VirtioBlockQueue => virtio::queue(process, submission),
            Opcode::VirtioNetworkQueue => network::addresses(Nic::Virtio, process, submission),
            Opcode::VirtioBlockNotify => virtio::notify(process, submission),
            Opcode::VirtioBlockInterrupt => return virtio::wait(self, process, submission),
            Opcode::NvmeAttach => device::attach(process, submission, |grant| {
                crate::nvme_driver::attach(
                    grant.owner,
                    grant.target,
                    grant.memory,
                    submission.length as usize,
                    submission.argument..submission.offset,
                )
            }),
            Opcode::E1000eAttach => device::attach(process, submission, |grant| {
                crate::e1000e::attach(
                    grant.owner,
                    grant.target,
                    grant.memory,
                    submission.length as usize,
                )
                .map(|generation| (generation, 0))
            }),
            Opcode::E1000eQueue => network::addresses(Nic::E1000e, process, submission),
            Opcode::GuestCreate => Self::create_guest(process, submission),
            Opcode::DeviceGrant => device::grant(process, submission),
            Opcode::DeviceMessage => return device::message(self, process, submission),
            Opcode::NetworkQueueOpen => network::open(process, submission),
            Opcode::NetworkInterrupt => return network::interrupt(self, process, submission),
            Opcode::EventOpen => event::open(process, submission),
            Opcode::EventRead => return event::read(self, submission),
            Opcode::ExtensionLoad => extension::load(self, process, submission),
            Opcode::ExtensionAttach => extension::attach(process, submission),
            Opcode::WorldMetrics => world::metrics(self, process, submission),
            Opcode::TraceRead => trace::read(self, process, submission),
            Opcode::Unknown(_) => refuse(token, status::UNKNOWN_OPCODE),
        })
    }

    fn duplicate(process: Process<'_, '_>, submission: Submission) -> Completion {
        let token = submission.token;
        let Ok(reservation) = process.table_ref.reserve_slot() else {
            return refuse(token, status::NO_HANDLE_SLOT);
        };

        // A cast would drop the high half of a word ring 3 wrote and admit undefined rights bits.
        let Some(declared) = u32::try_from(submission.argument)
            .ok()
            .and_then(Rights::from_bits)
        else {
            return refuse(token, status::DENIED);
        };

        let (object, held) = match process.table.resolve(process.context, submission.handle) {
            Ok(resolved) => resolved,
            Err(error) => return refuse(token, unresolved(error)),
        };
        if !held.contains(Rights::DUPLICATE) || held.attenuate(declared).is_none() {
            return refuse(token, status::DENIED);
        }
        let derivation = Derivation {
            site: Site::Duplicate,
            object,
            held,
            asked: declared,
            from: process.here.world,
        };
        let Some(allowed) = policy::derive(process.world, derivation) else {
            return refuse(token, status::DENIED);
        };
        // A close racing this duplicate may have taken the last reference since the resolve.
        if !object.acquire(process.world) {
            return refuse(token, status::BAD_HANDLE);
        }
        match reservation.install(process.context, object, allowed) {
            Ok(handle) => answer(token, handle),
            Err(_) => {
                object.release(process.world);
                refuse(token, status::DENIED)
            }
        }
    }

    // Entry in `argument`, stack top in `offset` and the thread's argument in `second`.
    fn create_thread(process: Process<'_, '_>, submission: Submission) -> Completion {
        let token = submission.token;
        let Some(owner) = thread::current_process() else {
            return refuse(token, status::DEAD);
        };
        let cpu = if let Some(nic) = Nic::from_flags(submission.flags)
            && submission.length == 0
        {
            let queue = network::resolve(
                process.context,
                process.table,
                submission.handle,
                Some(nic),
                Rights::READ,
            );
            match queue.and_then(|queue| queue.processor(owner)) {
                Ok(cpu) => Some(cpu),
                Err(code) => return refuse(token, code),
            }
        } else if submission.flags == flags::NVME_SHARD {
            match crate::nvme_driver::processor(
                owner,
                submission.handle,
                submission.length as usize,
            ) {
                Ok(cpu) => Some(cpu),
                Err(code) => return refuse(token, code),
            }
        } else if submission.flags == 0 && submission.handle == 0 && submission.length == 0 {
            None
        } else {
            return refuse(token, status::DENIED);
        };
        let start = Start {
            entry: submission.argument,
            stack: submission.offset,
            argument: submission.second,
        };
        match owner.spawn_thread(process.context, start, cpu) {
            Ok(()) => answer(token, 0),
            Err(ThreadRefusal::Denied) => refuse(token, status::DENIED),
            Err(ThreadRefusal::Busy) => refuse(token, status::BUSY),
            Err(ThreadRefusal::Limit) => refuse(token, status::LIMIT),
            Err(ThreadRefusal::NoMemory) => refuse(token, status::NO_MEMORY),
            Err(ThreadRefusal::Ended) => refuse(token, status::DEAD),
        }
    }

    fn create_guest(process: Process<'_, '_>, submission: Submission) -> Completion {
        let token = submission.token;
        let Ok(reservation) = process.table_ref.reserve_slot() else {
            return refuse(token, status::NO_HANDLE_SLOT);
        };
        let guest = match guest::create(process.context, process.world, submission.argument) {
            Ok(local) => ObjectRef::Guest(local),
            Err(code) => return refuse(token, code),
        };
        match reservation.install(process.context, guest, Allowed::minted(guest::RIGHTS)) {
            Ok(handle) => answer(token, handle),
            Err(_) => {
                guest.release(process.world);
                refuse(token, status::BAD_HANDLE)
            }
        }
    }

    fn close(process: Process<'_, '_>, submission: Submission) -> Completion {
        let closed = process
            .table
            .close(process.context, process.world, submission.handle);
        match closed {
            Ok(()) => answer(submission.token, 0),
            Err(_) => refuse(submission.token, status::BAD_HANDLE),
        }
    }

    // Filled in rounds from the world's stream, so a refused write stops before the next one.
    fn random(&self, process: Process<'_, '_>, submission: Submission) -> Completion {
        let token = submission.token;
        let Some((at, len)) = ring::buffer_bounds(&submission) else {
            return refuse(token, status::BAD_BUFFER);
        };
        let mut chunk = [0u8; RANDOM_CHUNK];
        let mut written = 0;
        let refusal = loop {
            if written == len {
                break None;
            }
            let round = &mut chunk[..RANDOM_CHUNK.min(len - written)];
            let is_filled = match self.replay() {
                Some(replay) => replay.random(round),
                None => process
                    .world
                    .fill_random(&mut *process.context, round)
                    .is_ok(),
            };
            if !is_filled {
                break Some(status::UNAVAILABLE);
            }
            if let Some(recording) = self.recording {
                recording.record(Kind::Random, round, None);
            }
            if !self.write_data(at + written, round) {
                break Some(status::BAD_BUFFER);
            }
            written += round.len();
        };
        wost::mm::wipe(&mut chunk);
        match refusal {
            None => answer(token, len as u64),
            Some(code) => refuse(token, code),
        }
    }

    fn defer(&self, submission: Submission) -> Option<u64> {
        // The clock is read before the leaf guard is taken, because a leaf guard encloses no call.
        let clock = self.clock();
        let due_ns = clock.now_ns().saturating_add(submission.argument);
        self.pending
            .lock_leaf()
            .insert(submission.token, PendingKind::Timer { due_ns })
            .map(|_| due_ns)
    }

    fn begin_settlement(&self, wanted: impl Fn(Pending) -> bool) -> Option<(usize, Pending)> {
        let mut pending = self.pending.lock_leaf();
        let (index, entry) = pending
            .slots
            .iter_mut()
            .enumerate()
            .filter_map(|(index, slot)| Some((index, slot.as_mut()?)))
            .filter(|(_, entry)| !entry.settling && wanted(**entry))
            .min_by_key(|(_, entry)| entry.id)?;
        entry.settling = true;
        Some((index, *entry))
    }

    fn settle_pending(&self, index: usize, entry: Pending, status: u32, value: u64) {
        self.settle_with(
            index,
            entry,
            Completion {
                token: entry.token,
                status,
                value,
                extra: 0,
            },
        );
    }

    fn settle_with(&self, index: usize, entry: Pending, completion: Completion) {
        let read_at = match entry.kind {
            PendingKind::ChannelRead { at, .. } => Some(at),
            _ => None,
        };
        self.answer(completion, index as u32 + 1, read_at);
        let mut pending = self.pending.lock_leaf();
        let Some(current) = pending.slots.get(index).copied().flatten() else {
            panic!("terminal work lost its pending entry");
        };
        assert!(
            current.settling && current.id == entry.id,
            "terminal work no longer owns its pending entry"
        );
        pending.slots[index] = None;
    }

    fn cancel(&self, here: QueueRef, submission: Submission) -> Completion {
        // Truncating a wider word would let a program end an operation it did not name.
        let Ok(target) = u32::try_from(submission.argument) else {
            return refuse(submission.token, status::NOT_FOUND);
        };
        let Some((index, entry)) =
            self.begin_settlement(|entry| entry.token == target && entry.kind.is_cancellable())
        else {
            return refuse(submission.token, status::NOT_FOUND);
        };
        if let PendingKind::ChannelCall { .. } = entry.kind {
            // A call its peer already decided completes with that outcome instead.
            let Some(completion) = call::end(self, index, entry, CallEvent::Cancel) else {
                self.unclaim(index, entry);
                return refuse(submission.token, status::NOT_FOUND);
            };
            self.settle_with(index, entry, completion);
        } else {
            self.settle_pending(index, entry, status::CANCELLED, 0);
        }
        Self::disarm(here, index, entry);
        Self::unwait(here, entry);
        // Unclaimed work goes now, so a queued OpenAt returns its slot promise before this reports.
        if entry.kind.is_queued_work() {
            work::cancel(here, index, entry.id);
        }
        self.served.fetch_add(1, Ordering::Release);
        answer(submission.token, u64::from(entry.token))
    }

    // `now` is asked before each settlement, since a completion can be the last record of a replay
    // that then goes on live with its clock moved.
    pub(crate) fn expire(&self, now: impl Fn() -> u64) -> usize {
        let clock_live = crate::time::is_calibrated();
        let clock = self.clock();
        let mut due = 0;
        loop {
            let now_ns = now();
            let Some((index, entry)) = self.begin_settlement(|entry| {
                entry
                    .kind
                    .deadline(clock)
                    .is_some_and(|deadline| !clock_live || deadline <= now_ns)
            }) else {
                break;
            };
            if let PendingKind::ChannelCall { .. } = entry.kind {
                match call::end(self, index, entry, CallEvent::Timeout) {
                    Some(completion) => self.settle_with(index, entry, completion),
                    None => {
                        self.outlive(index, entry);
                        continue;
                    }
                }
                due += 1;
                continue;
            }
            let deadline = entry.kind.deadline(clock).unwrap_or(now_ns);
            let (status, value) = match (clock_live, entry.kind) {
                (false, _) => (status::UNAVAILABLE, 0),
                (true, PendingKind::VirtioBlockInterrupt { .. }) => (status::TIMED_OUT, 0),
                (true, _) => (status::OK, clock.to_world_ns(deadline)),
            };
            self.settle_pending(index, entry, status, value);
            due += 1;
        }

        if due > 0 {
            self.served.fetch_add(due, Ordering::Release);
            self.waiters.wake_all();
        }
        due
    }

    // A call whose reply is being copied in stops the round; the teardown comes back for it.
    pub(crate) fn abandon(&self, here: QueueRef) -> usize {
        let mut ended = 0;
        while let Some((index, entry)) = self.begin_settlement(|entry| entry.kind.is_cancellable())
        {
            if let PendingKind::ChannelCall { .. } = entry.kind {
                let decided = || {
                    let world = registry::hold(here.world)?;
                    call::forget(self, &world, index, entry)
                };
                let Some(completion) =
                    call::end(self, index, entry, CallEvent::Cancel).or_else(decided)
                else {
                    self.unclaim(index, entry);
                    break;
                };
                self.settle_with(index, entry, completion);
                ended += 1;
                continue;
            }
            self.settle_pending(index, entry, status::CANCELLED, 0);
            Self::disarm(here, index, entry);
            Self::unwait(here, entry);
            if entry.kind.is_queued_work() {
                work::cancel(here, index, entry.id);
            }
            ended += 1;
        }

        if ended > 0 {
            self.served.fetch_add(ended, Ordering::Release);
        }
        ended
    }

    // A teardown must see this before it releases anything an operation could still reach.
    pub(crate) fn is_quiet(&self) -> bool {
        self.pending.lock_leaf().slots.iter().all(Option::is_none)
    }

    pub(crate) fn earliest_deadline(&self) -> Option<u64> {
        let clock = self.clock();
        self.pending
            .lock_leaf()
            .slots
            .iter()
            .flatten()
            .filter_map(|entry| entry.kind.deadline(clock))
            .min()
    }

    // `seen` is the completion tail the caller last read, so one posted since then ends the wait.
    pub(crate) fn wait(
        &self,
        context: &mut ThreadContext,
        here: QueueRef,
        table: TableRef,
        seen: u32,
    ) -> usize {
        let before = self.served_count();
        loop {
            let readied = self.readied.load(Ordering::Acquire);
            self.expire(|| self.decision_ns());
            self.serve_ready(context, here, table);
            self.waiters.pass_on();
            if self.served_count() != before
                || self.completion_tail() != seen
                || self.is_quiet()
                || crate::world::current_is_dying()
            {
                return self.served_since(before);
            }
            if self.may_sleep() {
                self.waiters
                    .wait_until(context, self.earliest_deadline(), || {
                        self.served_count() != before
                            || self.readied.load(Ordering::Acquire) != readied
                    });
            }
            self.turn(context);
        }
    }

    // Each ready read is performed here, in the reader's context, and pays for what it installs.
    fn serve_ready(&self, context: &mut ThreadContext, here: QueueRef, table: TableRef) -> usize {
        let Some((world, held)) = table.hold() else {
            return 0;
        };
        let caller = thread::current_process().and_then(ProcessRef::hold);
        let event_count = || caller.as_ref().map(|(_, process)| process.event_count());
        let mut served = 0;
        loop {
            let input_ready = crate::input::ready(here);
            let supplied = self.supplied_read();
            let logged = self.replay().and_then(Replaying::outside);
            let Some((index, entry)) = self.begin_settlement(|entry| match entry.kind {
                PendingKind::ChannelRead {
                    ready, endpoint, ..
                } => supplied == Some(entry.id) || (ready && logged != Some(endpoint)),
                PendingKind::ChannelCall { ready, .. } | PendingKind::LogAdvance { ready, .. } => {
                    ready
                }
                PendingKind::ReadInput => input_ready,
                PendingKind::DeviceMessage { generation } => {
                    crate::passthrough::message_waits(generation)
                }
                PendingKind::VirtioBlockInterrupt { cpu, after, .. } => {
                    crate::virtio_pci::driver::BLOCK.interrupt_sequence(cpu) != after
                }
                PendingKind::NetworkInterrupt { queue, cpu, after } => queue.sequence(cpu) != after,
                PendingKind::EventRead { after } => {
                    event_count().is_some_and(|count| count != after)
                }
                _ => false,
            }) else {
                break;
            };
            let process = Process {
                context: &mut *context,
                world: &world,
                table: &held,
                table_ref: table,
                here,
            };
            let outcome = match entry.kind {
                PendingKind::ChannelCall { .. } => Some(call::serve(self, process, index, entry)),
                PendingKind::VirtioBlockInterrupt {
                    generation, shard, ..
                } => Some(virtio::complete_interrupt(
                    process,
                    entry.token,
                    generation,
                    shard,
                )),
                PendingKind::NetworkInterrupt { queue, .. } => {
                    Some(network::complete_interrupt(process, entry.token, queue))
                }
                PendingKind::DeviceMessage { .. } => Some(answer(entry.token, 0)),
                PendingKind::EventRead { .. } => {
                    event_count().map(|count| answer(entry.token, count))
                }
                PendingKind::LogAdvance { log, after, .. } => {
                    Some(log::serve(process, entry.token, log, after))
                }
                PendingKind::ReadInput => {
                    let outcome = terminal::consume(here, entry.token);
                    if outcome.is_none() {
                        self.unclaim(index, entry);
                    }
                    outcome
                }
                _ => channel::serve_ready(self, process, index, entry),
            };
            if let Some(completion) = outcome {
                self.settle_with(index, entry, completion);
                served += 1;
            }
        }
        if served > 0 {
            self.served.fetch_add(served, Ordering::Release);
            self.waiters.wake_all();
        }
        served
    }

    pub(crate) fn served_since(&self, before: usize) -> usize {
        self.served_count().wrapping_sub(before)
    }
}

// The registers of a synchronous call that names an endpoint and a descriptor.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Exchange {
    pub(crate) endpoint: u64,
    pub(crate) buffer: u64,
    pub(crate) at: u64,
    pub(crate) deadline: u64,
}

// What one admission may reach: the caller's context, world and table, and this queue's name.
struct Process<'context, 'held> {
    context: &'context mut ThreadContext,
    world: &'held World,
    table: &'held Table,
    table_ref: TableRef,
    here: QueueRef,
}

// The submission fields an opcode reads and the flag bits it defines; every other field is zero.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Fields {
    handle: bool,
    second: bool,
    offset: bool,
    argument: bool,
    length: bool,
    buffer: bool,
    flags: u64,
}

impl Fields {
    const fn of(opcode: Opcode) -> Option<Self> {
        let none = Self {
            handle: false,
            second: false,
            offset: false,
            argument: false,
            length: false,
            buffer: false,
            flags: 0,
        };
        Some(match opcode {
            Opcode::Echo
            | Opcode::Timer
            | Opcode::Cancel
            | Opcode::GuestCreate
            | Opcode::DeviceMessage
            | Opcode::EventRead => Self {
                argument: true,
                ..none
            },
            Opcode::VirtioBlockQueue => Self {
                argument: true,
                length: true,
                offset: true,
                ..none
            },
            Opcode::VirtioNetworkQueue | Opcode::E1000eQueue => Self {
                handle: true,
                offset: true,
                ..none
            },
            Opcode::NetworkQueueOpen => Self {
                handle: true,
                argument: true,
                length: true,
                flags: flags::NETWORK_SHARD | flags::E1000E_SHARD,
                ..none
            },
            Opcode::VirtioBlockNotify => Self {
                argument: true,
                length: true,
                ..none
            },
            Opcode::Uptime | Opcode::ChannelCreate | Opcode::SpaceCreate | Opcode::EventOpen => {
                none
            }
            Opcode::VirtioBlockAttach => Self {
                handle: true,
                second: true,
                flags: flags::BLOCK_WRITE,
                ..none
            },
            Opcode::NvmeAttach => Self {
                handle: true,
                second: true,
                argument: true,
                offset: true,
                length: true,
                ..none
            },
            Opcode::E1000eAttach => Self {
                handle: true,
                second: true,
                length: true,
                ..none
            },
            Opcode::VirtioNetworkAttach
            | Opcode::WorldClone
            | Opcode::NetworkInterrupt
            | Opcode::ExtensionAttach
            | Opcode::LogTakeOver => Self {
                handle: true,
                second: true,
                ..none
            },
            Opcode::VirtioBlockInterrupt => Self {
                argument: true,
                second: true,
                offset: true,
                length: true,
                ..none
            },
            Opcode::Duplicate | Opcode::BufferRegister | Opcode::WorldProcess => Self {
                handle: true,
                argument: true,
                ..none
            },
            Opcode::WorldInspect => Self {
                handle: true,
                flags: flags::WORLD_SERVICE,
                ..none
            },
            Opcode::Close
            | Opcode::WorldKill
            | Opcode::WorldFreeze
            | Opcode::WorldResume
            | Opcode::WorldSnapshot
            | Opcode::WorldSave
            | Opcode::WorldLoad
            | Opcode::Wait
            | Opcode::DeviceGrant
            | Opcode::ReadInput => Self {
                handle: true,
                ..none
            },
            Opcode::OpenAt
            | Opcode::WriteConsole
            | Opcode::ImageOpen
            | Opcode::ExtensionLoad
            | Opcode::WorldDigest
            | Opcode::WorldMetrics => Self {
                handle: true,
                length: true,
                buffer: true,
                ..none
            },
            Opcode::Read | Opcode::ImageRead => Self {
                handle: true,
                offset: true,
                length: true,
                buffer: true,
                ..none
            },
            Opcode::TraceRead => Self {
                handle: true,
                second: true,
                argument: true,
                length: true,
                buffer: true,
                ..none
            },
            Opcode::ReadDirectory => Self {
                handle: true,
                length: true,
                buffer: true,
                flags: flags::DIRECTORY_RESUME,
                ..none
            },
            Opcode::Random => Self {
                length: true,
                buffer: true,
                ..none
            },
            Opcode::MemoryCreate => Self {
                second: true,
                argument: true,
                flags: flags::SHAREABLE
                    | flags::BLOCK_QUEUE
                    | flags::NETWORK_QUEUE
                    | flags::E1000E_QUEUE
                    | flags::NVME_QUEUE,
                ..none
            },
            Opcode::WorldRecord => Self {
                handle: true,
                second: true,
                argument: true,
                flags: flags::REPLAY,
                ..none
            },
            Opcode::LogAdvance | Opcode::WorldExport => Self {
                handle: true,
                second: true,
                argument: true,
                ..none
            },
            Opcode::WorldDiff | Opcode::WorldImport => Self {
                handle: true,
                second: true,
                offset: true,
                argument: true,
                ..none
            },
            Opcode::MemoryCopy => Self {
                handle: true,
                second: true,
                offset: true,
                argument: true,
                length: true,
                ..none
            },
            Opcode::MemorySeal => Self {
                handle: true,
                second: true,
                flags: flags::SEAL_READ | flags::SEAL_EXECUTE,
                ..none
            },
            Opcode::Reserve => Self {
                handle: true,
                offset: true,
                argument: true,
                flags: (flags::RESERVE_ALIGNMENT + 1).next_power_of_two() - 1,
                ..none
            },
            Opcode::Map => Self {
                handle: true,
                second: true,
                offset: true,
                argument: true,
                length: true,
                flags: flags::MAP_WRITE | flags::MAP_EXECUTE | flags::MAP_PRIVATE_WRITE,
                ..none
            },
            Opcode::Unmap => Self {
                handle: true,
                argument: true,
                length: true,
                ..none
            },
            Opcode::WorldCreate => Self {
                second: true,
                buffer: true,
                ..none
            },
            Opcode::ProcessSpawn => Self {
                buffer: true,
                ..none
            },
            Opcode::ThreadCreate => Self {
                handle: true,
                second: true,
                offset: true,
                argument: true,
                length: true,
                flags: flags::NETWORK_SHARD | flags::NVME_SHARD | flags::E1000E_SHARD,
                ..none
            },
            Opcode::ChannelWrite | Opcode::ChannelRead | Opcode::Reply => Self {
                handle: true,
                buffer: true,
                ..none
            },
            Opcode::ChannelCall => Self {
                handle: true,
                argument: true,
                buffer: true,
                ..none
            },
            Opcode::Unknown(_) => return None,
        })
    }

    const fn admit(self, submission: &Submission) -> bool {
        submission.flags & !self.flags == 0
            && (self.handle || submission.handle == 0)
            && (self.second || submission.second == 0)
            && (self.offset || submission.offset == 0)
            && (self.argument || submission.argument == 0)
            && (self.length || submission.length == 0)
            && (self.buffer || (submission.buffer == 0 && submission.at == 0))
    }
}

fn answer(token: u32, value: u64) -> Completion {
    Completion {
        token,
        status: status::OK,
        value,
        extra: 0,
    }
}

// A handle whose object died in transit answers `DEAD`, one its world's policy keeps from moving
// `DENIED`, and any other that does not resolve `BAD_HANDLE`.
fn unresolved(error: HandleError) -> u32 {
    match error {
        HandleError::Gone => status::DEAD,
        HandleError::Refused => status::DENIED,
        _ => status::BAD_HANDLE,
    }
}

fn refuse(token: u32, status: u32) -> Completion {
    Completion {
        token,
        status,
        value: 0,
        extra: 0,
    }
}
