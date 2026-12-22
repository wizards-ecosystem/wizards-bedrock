use core::num::NonZeroU64;
use core::ops::{Deref, Range};
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use native_abi::Call;
use native_abi::replay::{self, Kind, Start};
use native_abi::ring::{Opcode, Submission, status};
use world_tree::{Limits, NodeRef};
use wost::arch::current::cpu::CounterAccess;
use wost::mm;
use wost::mm::pool;
use wost::mm::slab::{Hold, Released};
use wost::sync::{Leaf, SpinLock};

use super::{World, current_is_dying, registry};
use crate::arena::{Local, Pool};
use crate::memory::{self, MemoryObject};
use crate::queue::{Queue, QueueRef};
use crate::thread::{self, ThreadContext};
use crate::timepage::WorldClock;
use crate::wait::WaitQueue;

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
        | Opcode::SpaceCreate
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

// The log a world is recorded into. Weak: the root's handle is what keeps the log.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Recording {
    owner: NodeRef,
    log: Local<Log>,
}

// A byte ring over a sealable object of the root, which no other world can be given or map.
// Positions count bytes from the start of the stream and never wrap.
#[derive(Debug)]
pub(crate) struct Log {
    memory: Local<MemoryObject>,
    capacity: u64,
    // The queue of the process that holds the log's one handle.
    reader: QueueRef,
    writer: SpinLock<Leaf, Writer>,
    // Whole records up to here are the reader's.
    published: AtomicU64,
    // Bytes up to here are the writer's again.
    acknowledged: AtomicU64,
    ended: AtomicBool,
    closed: AtomicBool,
    room: WaitQueue,
}

// Only the world's one thread appends, then the reaper once that thread is gone. The lock covers
// the words, never the copy into the log.
#[derive(Clone, Copy, Debug)]
struct Writer {
    world: Option<NodeRef>,
    position: u64,
    sequence: NonZeroU64,
    // Room for a whole turn is reserved; without it a record of a dying world is dropped.
    open: bool,
}

pub(crate) type LogPool = Pool<Log, 4>;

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
) -> Result<Local<Log>, u32> {
    let admitted = owner
        .memories
        .hold(memory)
        .ok_or(status::BAD_HANDLE)
        .and_then(|object| {
            if object.bytes() < replay::LOG_BYTES as u64 {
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
    Ok(owner.logs.insert(&mut earmark, || Log {
        memory,
        capacity,
        reader,
        writer: SpinLock::new(Writer {
            world: None,
            position: 0,
            sequence: NonZeroU64::MIN,
            open: false,
        }),
        published: AtomicU64::new(0),
        acknowledged: AtomicU64::new(0),
        ended: AtomicBool::new(false),
        closed: AtomicBool::new(false),
        room: WaitQueue::new(),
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

    // `false`, with nothing changed, for a position the reader could not have reached.
    pub(crate) fn acknowledge(&self, position: u64) -> bool {
        let published = self.published.load(Ordering::Acquire);
        let moved =
            self.acknowledged
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |previous| {
                    (previous..=published)
                        .contains(&position)
                        .then_some(position)
                });
        if moved.is_ok() {
            self.room.wake_all();
        }
        moved.is_ok()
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
        let header = self.header..self.header + replay::INBOUND_HEADER;
        let message = self.header + native_abi::message::BYTES_AT;
        [header, message..message + self.message]
    }
}

impl Recording {
    pub(crate) const fn new(owner: NodeRef, log: Local<Log>) -> Self {
        Self { owner, log }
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
    pub(super) fn start(self, world: &World, identity: u64, clock: &WorldClock) -> Option<()> {
        let log = hold(self.owner, self.log)?;
        log.writer.lock_leaf().world = Some(world.node());
        let mut payload = Start {
            ring: native_abi::ring::VERSION,
            entry: u32::try_from(native_abi::entry::VERSION).ok()?,
            time_page: native_abi::timepage::VERSION,
            identity: NonZeroU64::new(identity)?,
            origin_ns: clock.now_ns(),
            key: world.key.0,
        };
        let mut bytes = payload.encode();
        log.append(Kind::Start, &bytes, None);
        mm::wipe(&mut bytes);
        mm::wipe(&mut payload.key);
        self.publish(&log);
        Some(())
    }

    // Once when a call is admitted and once after each wait: hands over what was written, waits for
    // room for all the world can be told before it next waits, and moves its clock. `false` in a
    // dying world, which reaches ring 3 no more.
    pub(crate) fn turn(self, context: &mut ThreadContext, clock: &WorldClock) -> bool {
        let Some(log) = hold(self.owner, self.log) else {
            return false;
        };
        self.publish(&log);
        let end = {
            let mut writer = log.writer.lock_leaf();
            writer.open = false;
            writer.position + (replay::TURN_BYTES + replay::END_BYTES) as u64
        };
        let has_room = || end - log.acknowledged.load(Ordering::Acquire) <= log.capacity;
        let is_closed = || log.closed.load(Ordering::Acquire);
        while !has_room() {
            if is_closed() || current_is_dying() {
                return false;
            }
            log.room.wait_unless(context, || has_room() || is_closed());
        }
        log.writer.lock_leaf().open = true;
        log.append(Kind::Time, &clock.advance().to_le_bytes(), None);
        true
    }

    // Before the caller lets ring 3 see what the record holds.
    pub(crate) fn record(self, kind: Kind, payload: &[u8], inbound: Option<Inbound<'_>>) {
        if let Some(log) = hold(self.owner, self.log).filter(|log| log.writer().open) {
            log.append(kind, payload, inbound);
        }
    }

    pub(crate) fn commit(self) {
        if let Some(log) = hold(self.owner, self.log) {
            self.publish(&log);
        }
    }

    // The process ended and its thread is gone, so this is the last record.
    pub(crate) fn end(self, kind: u64, detail: u64) {
        let Some(log) = hold(self.owner, self.log) else {
            return;
        };
        log.append(Kind::End, &replay::pair(kind, detail), None);
        log.writer.lock_leaf().open = false;
        log.published
            .store(log.writer().position, Ordering::Release);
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
    fn append(&self, kind: Kind, payload: &[u8], inbound: Option<Inbound<'_>>) {
        let spans = inbound.map_or([0..0, 0..0], |inbound| inbound.spans());
        let length = payload.len() + spans[0].len() + spans[1].len();
        let Writer {
            position, sequence, ..
        } = self.writer();
        let end = position + (replay::HEADER_BYTES + length) as u64;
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
