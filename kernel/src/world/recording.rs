use core::num::NonZeroU64;
use core::ops::{Deref, Range};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use native_abi::replay::{self as format, Kind, Start};
use native_abi::ring::{Opcode, Submission, status};
use native_abi::{Call, Rights};
use world_tree::{Limits, NodeRef};
use wost::arch::current::cpu::CounterAccess;
use wost::mm;
use wost::mm::pool;
use wost::mm::slab::{Hold, Released};
use wost::sync::{Leaf, SpinLock};

use super::{World, current_is_dying, registry};
use crate::arena::{Local, Pool};
use crate::channel::Endpoint;
use crate::memory::{self, MemoryObject};
use crate::object::ObjectRef;
use crate::queue::{Queue, QueueRef};
use crate::thread::{self, ThreadContext};
use crate::timepage::WorldClock;
use crate::wait::WaitQueue;

mod replay;

use replay::Next;
pub(crate) use replay::{Replaying, Supplied};

const COPY_CHUNK: usize = 256;

// One thread whose every input is logged or refused. A world that does not fit is never recorded.
pub(super) fn admits_world(
    limits: Limits,
    counter: CounterAccess,
    processes: u32,
    has_guest: bool,
) -> bool {
    !has_guest
        && limits.threads == 1
        && limits.descendants == 0
        && counter == CounterAccess::Trapped
        && processes == 1
}

// What a recorded world may ask for; anything not named here, and so anything new, is refused.
pub(crate) const fn admits_call(call: Call) -> bool {
    matches!(
        call,
        Call::Exit
            | Call::ThreadExit
            | Call::RingEnter
            | Call::RingWait
            | Call::ThreadBase
            | Call::Call
            | Call::Receive
            | Call::ReplyReceive
            | Call::Uptime
            | Call::EventWait
            | Call::EventSignal
            | Call::Checkpoint
    )
}

pub(crate) const fn admits_operation(submission: &Submission) -> bool {
    match submission.opcode {
        Opcode::Echo
        | Opcode::Uptime
        | Opcode::Duplicate
        | Opcode::Close
        | Opcode::Timer
        | Opcode::Cancel
        | Opcode::Random
        | Opcode::MemoryCopy
        | Opcode::MemorySeal
        | Opcode::Reserve
        | Opcode::Map
        | Opcode::Unmap
        | Opcode::ChannelCreate
        | Opcode::ChannelRead
        | Opcode::ChannelWrite => true,
        // Another world can write a shareable object at any moment.
        Opcode::MemoryCreate => submission.flags == 0,
        _ => false,
    }
}

// Handles neither leave nor enter a recorded world, and no other world spawns or lends into it.
pub(crate) fn admits_authority(world: &World) -> bool {
    world.recording().is_none()
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Direction {
    Record,
    Replay,
}

// The log a world is recorded into or replayed from. Weak: the root's handle keeps the log.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Recording {
    owner: NodeRef,
    log: Local<Log>,
    direction: Direction,
}

// Where the next record comes from. A recording is `Live` from the start.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Stage {
    // The root, which hands over more as it goes.
    Fed,
    // As `Fed`, while one operation prepares the takeover.
    Claimed,
    // The root, which hands over nothing more. The first need of a record past the last one is `Live`.
    Final,
    // The world, which writes it.
    Live,
}

// A byte ring over a sealable object of the root, which no other world can be given or map.
// Positions count bytes from the start of the stream and never wrap. In a replay the root writes and
// the kernel reads, and each position keeps its owner.
#[derive(Debug)]
pub(crate) struct Log {
    memory: Local<MemoryObject>,
    capacity: u64,
    // The queue of the process that holds the log's one handle.
    reader: QueueRef,
    writer: SpinLock<Leaf, Writer>,
    // The kernel's: whole records up to here are the root's to read, or room it may fill again.
    published: AtomicU64,
    // The root's: bytes up to here are the kernel's to write again, or to replay. Moves only under
    // the writer's lock, so none are handed over once the log is final.
    acknowledged: AtomicU64,
    ended: AtomicBool,
    closed: AtomicBool,
    room: WaitQueue,
    // Only a replay's.
    next: Option<SpinLock<Leaf, Next>>,
    // Why a replay stopped, a `format::check`.
    check: AtomicU64,
    // Set as the log ends.
    last: AtomicU64,
}

// Only the world's one thread appends, then the reaper once that thread is gone. The lock covers
// the words, never the copy into the log.
#[derive(Clone, Copy, Debug)]
struct Writer {
    world: Option<NodeRef>,
    stage: Stage,
    position: u64,
    sequence: NonZeroU64,
    // Room for a whole turn is reserved; without it a record of a dying world is dropped.
    open: bool,
    // The identity the world was cloned under.
    identity: Option<NonZeroU64>,
    // The one endpoint with a peer outside the world, and the rights of its handle. In a replay the
    // log stands for that peer.
    outside: Option<(Local<Endpoint>, Rights)>,
    // The newest snapshot taken at the checkpoint the world is parked at.
    captured: Option<[u8; 16]>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Turn {
    // The world is dying and reaches ring 3 no more.
    Refused,
    Served,
    // The log names a snapshot of the checkpoint the world leaves.
    WentOn,
}

pub(crate) type LogPool = Pool<Log, 1>;

// A counted hold, so whichever of the reader's handle and the world's thread lets go last ends the
// log.
pub(crate) struct Held {
    owner: Hold<World>,
    local: Local<Log>,
    log: Option<Hold<Log>>,
}

impl Deref for Held {
    type Target = Log;

    fn deref(&self) -> &Log {
        self.log
            .as_deref()
            .unwrap_or_else(|| panic!("a held log lost its hold"))
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        drop(self.log.take());
        put(&self.owner, self.local);
    }
}

fn put(owner: &World, local: Local<Log>) {
    if let Ok(Released::NowZero) = owner.logs.release(local) {
        match owner.logs.remove(local) {
            Ok(log) => memory::unpin(owner, log.memory),
            Err(reason) => panic!("a log ended while it was held: {reason}"),
        }
    }
}

// Takes over the caller's pin of `memory`; a refusal gives it back.
pub(crate) fn create(
    context: &mut ThreadContext,
    owner: &World,
    memory: Local<MemoryObject>,
    reader: QueueRef,
    direction: Direction,
) -> Result<Local<Log>, u32> {
    let admitted = owner
        .memories
        .hold(memory)
        .ok_or(status::BAD_HANDLE)
        .and_then(|object| {
            if object.bytes() < format::LOG_BYTES as u64 {
                return Err(status::TOO_SMALL);
            }
            let earmark = LogPool::earmark(context, owner.arena(), 1)
                .map_err(|_: pool::Refused| status::NO_MEMORY)?;
            Ok((object.bytes(), earmark))
        });
    let (capacity, mut earmark) = match admitted {
        Ok(admitted) => admitted,
        Err(code) => {
            memory::unpin(owner, memory);
            return Err(code);
        }
    };
    // The root wrote the first record before it asked, and hands over the rest as it goes.
    let (handed, stage) = match direction {
        Direction::Record => (0, Stage::Live),
        Direction::Replay => (format::START_BYTES as u64, Stage::Fed),
    };
    Ok(owner.logs.insert(&mut earmark, || Log {
        memory,
        capacity,
        reader,
        writer: SpinLock::new(Writer {
            world: None,
            stage,
            position: 0,
            sequence: NonZeroU64::MIN,
            open: false,
            identity: None,
            outside: None,
            captured: None,
        }),
        published: AtomicU64::new(0),
        acknowledged: AtomicU64::new(handed),
        ended: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        room: WaitQueue::new(),
        next: (direction == Direction::Replay).then(|| SpinLock::new(Next::EMPTY)),
        check: AtomicU64::new(0),
        last: AtomicU64::new(0),
    }))
}

// The handle goes and its world with it, since nothing may run on unrecorded.
pub(crate) fn release(owner: &World, local: Local<Log>) {
    if let Some(log) = hold(owner.node(), local) {
        if let Some(world) = log.writer().world {
            super::kill(world);
        }
        log.closed.store(true, Ordering::Release);
        log.room.wake_all();
        log.reader.log_advanced(local, &log);
    }
    put(owner, local);
}

pub(crate) fn hold(owner: NodeRef, local: Local<Log>) -> Option<Held> {
    let owner = registry::hold(owner)?;
    owner.logs.acquire(local).ok()?;
    let log = owner.logs.hold(local);
    Some(Held { owner, local, log })
}

impl Log {
    fn writer(&self) -> Writer {
        *self.writer.lock_leaf()
    }

    // `false`, with nothing changed, for a position the root could not have reached.
    pub(crate) fn acknowledge(&self, position: u64) -> bool {
        let is_reachable = {
            let writer = self.writer.lock_leaf();
            let published = self.published.load(Ordering::Acquire);
            let previous = self.acknowledged.load(Ordering::Acquire);
            let furthest = match writer.stage {
                Stage::Fed | Stage::Claimed => published.saturating_add(self.capacity),
                Stage::Final | Stage::Live => published.max(previous),
            };
            let is_reachable = (previous..=furthest).contains(&position);
            if is_reachable {
                self.acknowledged.store(position, Ordering::Release);
            }
            is_reachable
        };
        if is_reachable {
            self.room.wake_all();
        }
        is_reachable
    }

    // The writer's position once it is not `after`, `DEAD` once it never will be, else `None`.
    pub(crate) fn advanced(&self, after: u64) -> Option<Result<u64, u32>> {
        // Read before the position, which the writer moves for the last time before it ends.
        let ended = self.ended.load(Ordering::Acquire) || self.closed.load(Ordering::Acquire);
        let published = self.published.load(Ordering::Acquire);
        if published != after {
            Some(Ok(published))
        } else {
            ended.then_some(Err(status::DEAD))
        }
    }

    // Of an ended log: the number of its last record, or of the one that stopped a replay, and why.
    pub(crate) fn verdict(&self) -> (u64, u64) {
        (
            self.last.load(Ordering::Acquire),
            self.check.load(Ordering::Acquire),
        )
    }
}

// Bytes a kernel answer left in the world's buffer 0: the descriptor's header and the message.
#[derive(Clone, Copy)]
pub(crate) struct Inbound<'queue> {
    pub(crate) queue: &'queue Queue,
    pub(crate) header: usize,
    pub(crate) message: usize,
}

impl Inbound<'_> {
    fn spans(&self) -> [Range<usize>; 2] {
        let header = self.header..self.header + format::INBOUND_HEADER;
        let message = self.header + native_abi::message::BYTES_AT;
        [header, message..message + self.message]
    }
}

impl Recording {
    pub(crate) const fn new(owner: NodeRef, log: Local<Log>, direction: Direction) -> Self {
        Self {
            owner,
            log,
            direction,
        }
    }

    // The caller's, when its world is recorded. The clock answers first, from words no lock guards.
    pub(crate) fn current() -> Option<Self> {
        let world = thread::current()?.world();
        if !registry::clock(world)?.is_recorded() {
            return None;
        }
        registry::hold(world)?.recording()
    }

    // The first record, before any thread of the world runs.
    pub(super) fn start(
        self,
        clock: &WorldClock,
        (snapshot, is_connected): ([u8; 16], bool),
    ) -> Option<()> {
        let log = hold(self.owner, self.log)?;
        let mut start = log.describe(clock, snapshot, (is_connected, false))?;
        log.append_start(&mut start);
        self.publish(&log);
        Some(())
    }

    pub(super) fn attach(self, world: &World, identity: u64) -> Option<()> {
        let log = hold(self.owner, self.log)?;
        let mut writer = log.writer.lock_leaf();
        writer.world = Some(world.node());
        writer.identity = NonZeroU64::new(identity);
        Some(())
    }

    pub(super) fn connect(self, endpoint: Local<Endpoint>, rights: Rights) {
        if let Some(log) = hold(self.owner, self.log) {
            log.writer.lock_leaf().outside = Some((endpoint, rights));
        }
    }

    // Only while the capture keeps the world parked, so the world's next turn is the one that leaves.
    pub(super) fn captured(self, snapshot: [u8; 16]) {
        if let Some(log) = hold(self.owner, self.log) {
            log.writer.lock_leaf().captured = Some(snapshot);
        }
    }

    // Once when a call is admitted and once after each wait: hands over what was written, waits for
    // room for all the world can be told before it next waits, and moves its clock. `false` in a
    // dying world, which reaches ring 3 no more.
    pub(crate) fn turn(self, context: &mut ThreadContext, clock: &WorldClock) -> bool {
        self.pass_turn(context, clock) != Turn::Refused
    }

    // As `turn`, for a world that leaves its checkpoint. If a snapshot was taken there, the log says
    // that the world goes on from it, before the time it leaves at.
    pub(super) fn leave(self, context: &mut ThreadContext, clock: &WorldClock) -> Turn {
        let followed = match self.replaying() {
            None => false,
            Some(replay) => match replay.follow(context, clock) {
                Some(followed) => followed,
                None => return Turn::Refused,
            },
        };
        match self.pass_turn(context, clock) {
            Turn::Served if followed => Turn::WentOn,
            turn => turn,
        }
    }

    fn pass_turn(self, context: &mut ThreadContext, clock: &WorldClock) -> Turn {
        if let Some(replay) = self.replaying()
            && let Some(is_served) = replay.turn(context, clock)
        {
            return if is_served {
                Turn::Served
            } else {
                Turn::Refused
            };
        }
        let Some(log) = hold(self.owner, self.log) else {
            return Turn::Refused;
        };
        self.publish(&log);
        let end = {
            let mut writer = log.writer.lock_leaf();
            writer.open = false;
            writer.position + (format::TURN_BYTES + format::END_BYTES) as u64
        };
        let has_room = || end - log.acknowledged.load(Ordering::Acquire) <= log.capacity;
        let is_closed = || log.closed.load(Ordering::Acquire);
        while !has_room() {
            if is_closed() || current_is_dying() {
                return Turn::Refused;
            }
            log.room.wait_unless(context, || has_room() || is_closed());
        }
        if current_is_dying() {
            return Turn::Refused;
        }
        let captured = {
            let mut writer = log.writer.lock_leaf();
            writer.open = true;
            writer.captured.take()
        };
        let mut start = captured.and_then(|snapshot| log.going_on(context, clock, snapshot));
        let turn = match &mut start {
            Some(start) => {
                log.append_start(start);
                Turn::WentOn
            }
            None => Turn::Served,
        };
        log.append(Kind::Time, &clock.advance().to_le_bytes(), None);
        turn
    }

    // Before the caller lets ring 3 see what the record holds. A dying world sees nothing more, and
    // its answers may already be those of its end, so the log stops at the last record it lived by.
    pub(crate) fn record(self, kind: Kind, payload: &[u8], inbound: Option<Inbound<'_>>) {
        if let Some(replay) = self.replaying() {
            return replay.agree(kind, payload, inbound);
        }
        if current_is_dying() {
            return;
        }
        if let Some(log) = hold(self.owner, self.log).filter(|log| log.writer().open) {
            log.append(kind, payload, inbound);
        }
    }

    pub(crate) fn commit(self) {
        if let Some(log) = hold(self.owner, self.log) {
            self.publish(&log);
        }
    }

    // Before a message, an answer or a close leaves the world: whoever sees it finds in the log all
    // it can depend on. `false` in a dying world, whose last inputs were not logged.
    pub(crate) fn may_send(self) -> bool {
        self.commit();
        !current_is_dying()
    }

    // `false` in a replay, whose log says what the wait ended with. A world that sleeps owes the root
    // no record.
    pub(crate) fn may_sleep(self) -> bool {
        if self.replaying().is_some() {
            return false;
        }
        self.commit();
        true
    }

    // The process ended and its thread is gone, so this is the last record.
    pub(crate) fn end(self, kind: u64, detail: u64) {
        let Some(log) = hold(self.owner, self.log) else {
            return;
        };
        match self.replaying() {
            None => log.append(Kind::End, &format::pair(kind, detail), None),
            Some(_) => log.conclude(kind, detail),
        }
        log.writer.lock_leaf().open = false;
        let Writer {
            position, sequence, ..
        } = log.writer();
        let is_stopped = log.check.load(Ordering::Acquire) != 0;
        log.last
            .store(sequence.get() - u64::from(!is_stopped), Ordering::Release);
        log.published.store(position, Ordering::Release);
        log.ended.store(true, Ordering::Release);
        log.reader.log_advanced(self.log, &log);
    }

    fn publish(self, log: &Log) {
        let position = log.writer().position;
        if log.published.swap(position, Ordering::AcqRel) != position {
            log.reader.log_advanced(self.log, log);
        }
    }
}

impl Held {
    // The record of a clone of `snapshot` that is this world. Its caller wipes the key.
    fn describe(
        &self,
        clock: &WorldClock,
        snapshot: [u8; 16],
        (is_connected, goes_on): (bool, bool),
    ) -> Option<Start> {
        let Writer {
            world, identity, ..
        } = self.writer();
        Some(Start {
            ring: native_abi::ring::VERSION,
            entry: u32::try_from(native_abi::entry::VERSION).ok()?,
            time_page: native_abi::timepage::VERSION,
            is_connected,
            goes_on,
            identity: identity?,
            origin_ns: clock.now_ns(),
            key: registry::hold(world?)?.key.0,
            snapshot,
        })
    }

    // The same as the calling world leaves the checkpoint `snapshot` was taken at. `None` when it
    // holds an open endpoint other than the outside one, whose queue no snapshot has, or is parked
    // where no capture is admitted.
    fn going_on(
        &self,
        context: &mut ThreadContext,
        clock: &WorldClock,
        snapshot: [u8; 16],
    ) -> Option<Start> {
        let (world, process) = thread::current_process()?.hold()?;
        let (_, table) = process.objects().table.hold()?;
        let is_connected = match table.endpoint(context) {
            None | Some(ObjectRef::Dead(_)) => false,
            Some(ObjectRef::Endpoint(held))
                if self
                    .writer()
                    .outside
                    .is_some_and(|(outside, _)| outside == held) =>
            {
                true
            }
            Some(_) => return None,
        };
        let permit = world.mapping_read(context)?;
        if !process.admits_parked(context, &world, &permit) {
            return None;
        }
        self.describe(clock, snapshot, (is_connected, true))
    }

    // Wipes the key from `start` once the log holds it.
    fn append_start(&self, start: &mut Start) {
        let mut bytes = start.encode();
        self.append(Kind::Start, &bytes, None);
        mm::wipe(&mut bytes);
        mm::wipe(&mut start.key);
    }

    fn append(&self, kind: Kind, payload: &[u8], inbound: Option<Inbound<'_>>) {
        let spans = inbound.map_or([0..0, 0..0], |inbound| inbound.spans());
        let length = payload.len() + spans[0].len() + spans[1].len();
        let Writer {
            position, sequence, ..
        } = self.writer();
        let end = position + (format::HEADER_BYTES + length) as u64;
        let (Some(header), Some(next)) = (kind.header(sequence, length), sequence.checked_add(1))
        else {
            panic!("a log record outgrew its header");
        };
        assert!(
            end - self.acknowledged.load(Ordering::Acquire) <= self.capacity,
            "a log record outgrew the room its turn reserved"
        );
        let mut at = position;
        self.write(&mut at, &header);
        self.write(&mut at, payload);
        if let Some(Inbound { queue, .. }) = inbound {
            let mut chunk = [0; COPY_CHUNK];
            for mut span in spans {
                while !span.is_empty() {
                    let bytes = &mut chunk[..COPY_CHUNK.min(span.len())];
                    assert!(
                        queue.read_buffer(span.start, bytes),
                        "a delivered message lay outside buffer 0"
                    );
                    self.write(&mut at, bytes);
                    span.start += bytes.len();
                }
            }
        }
        let mut writer = self.writer.lock_leaf();
        writer.position = end;
        writer.sequence = next;
    }

    fn write(&self, at: &mut u64, bytes: &[u8]) {
        let Some(memory) = self.owner.memories.hold(self.memory) else {
            panic!("a log outlived its memory");
        };
        let offset = *at % self.capacity;
        let (first, wrapped) = bytes.split_at(
            usize::try_from(self.capacity - offset).map_or(bytes.len(), |n| n.min(bytes.len())),
        );
        assert!(
            memory.write(offset, first) && memory.write(0, wrapped),
            "a log's memory refused a write its writer admits"
        );
        *at += bytes.len() as u64;
    }
}
