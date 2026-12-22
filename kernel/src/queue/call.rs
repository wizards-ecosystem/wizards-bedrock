use core::sync::atomic::{AtomicU64, Ordering};

use channel_state::{CallEvent, CallState, Cell, CellRefusal};
use native_abi::Rights;
use native_abi::message::{BYTES, BYTES_AT, DELIVERED, FLAGS_AT, REPLY_REFUSED};
use native_abi::replay::Kind;
use native_abi::ring::{Completion, Opcode, SUBMISSIONS, Submission, status};
use world_tree::NodeRef;
use wost::mm::pool::{self, ArenaFrame, Earmark, FrameKind};
use wost::mm::slab::Hold;
use wost::sync::{Leaf, SpinLock};

use super::channel::{
    Message, Room, attempt, describe, endpoint, header, install, read_message, room, send, take,
};
use super::{
    Exchange, Pending, PendingKind, Process, Queue, QueueRef, answer, refuse, replay, unresolved,
};
use crate::arena::Local;
use crate::channel::{self, ArmRefusal, Endpoint, Moved, NONE_MOVED, NONE_RECEIVED, Reader};
use crate::handle::{Reservations, TableRef};
use crate::object::ObjectRef;
use crate::policy::{self, Allowed, Derivation, Site};
use crate::thread::{self, Thread, ThreadContext, ThreadRef};
use crate::world::recording::Replaying;
use crate::world::{self, World, tally};

pub(crate) const RIGHTS: Rights = Rights::TRANSFER.union(Rights::WRITE);

pub(super) const NEVER: u64 = u64::MAX;

const SLOT_BITS: u32 = 3;

// Set in a call word whose cell lies in a thread record rather than a pending slot.
const THREAD: u64 = 1 << SLOT_BITS;

const TAG_BITS: u32 = SLOT_BITS + 1;

const _: () = assert!(
    SUBMISSIONS <= 1 << SLOT_BITS,
    "a call names its pending slot in three bits"
);

// Where a caller waits: a ring call in a pending slot of its queue, a synchronous call in its
// thread's record.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Home {
    Ring { queue: QueueRef, slot: usize },
    Thread(ThreadRef),
}

// A call names where its caller waits and that cell's generation, below 2^60, so the word holds
// it above the four tag bits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Caller {
    home: Home,
    generation: u64,
}

impl Caller {
    // A caller a replay only has the log of. No call of its world takes a pending slot, so no cell
    // ever reaches this generation and nothing can answer.
    pub(super) fn outside(here: QueueRef) -> Self {
        Self {
            home: Home::Ring {
                queue: here,
                slot: 0,
            },
            generation: u64::MAX >> TAG_BITS,
        }
    }

    pub(crate) fn world(self) -> NodeRef {
        match self.home {
            Home::Ring { queue, .. } => queue.world,
            Home::Thread(thread) => thread.world(),
        }
    }

    pub(crate) fn to_words(self) -> [u64; 3] {
        let call = self.generation << TAG_BITS;
        match self.home {
            Home::Ring { queue, slot } => {
                let world = queue.world;
                [
                    u64::from(world.node) << u32::BITS | u64::from(world.generation),
                    queue.queue.to_bits(),
                    call | slot as u64,
                ]
            }
            Home::Thread(thread) => {
                let [world, local] = thread.tag();
                [world, local, call | THREAD]
            }
        }
    }

    pub(crate) fn from_words([world, place, call]: [u64; 3]) -> Self {
        let home = if call & THREAD == 0 {
            Home::Ring {
                queue: QueueRef {
                    world: NodeRef {
                        node: (world >> u32::BITS) as u32,
                        generation: world as u32,
                    },
                    queue: Local::from_bits(place),
                },
                slot: (call & ((1 << SLOT_BITS) - 1)) as usize,
            }
        } else {
            Home::Thread(ThreadRef::from_tag([world, place]))
        };
        Self {
            home,
            generation: call >> TAG_BITS,
        }
    }
}

// What the policy of `world` says of the right to answer `caller` there.
pub(crate) fn right(world: &World, caller: Caller) -> Option<Allowed> {
    let derivation = Derivation {
        site: Site::Reply,
        object: ObjectRef::Reply(caller),
        held: RIGHTS,
        asked: RIGHTS,
        from: caller.world(),
    };
    policy::derive(world, derivation)
}

// The cell a caller waits on, held for one step in the caller's world.
enum Callee {
    Ring(Hold<Queue>, usize),
    Thread(Hold<Thread>),
}

impl Callee {
    fn find(there: &World, caller: Caller) -> Option<Self> {
        match caller.home {
            Home::Ring { queue, slot } => {
                let held = there.queues.hold(queue.queue)?;
                (slot < held.calls.len()).then_some(Self::Ring(held, slot))
            }
            Home::Thread(thread) => thread.hold_in(there).map(Self::Thread),
        }
    }

    fn slot(&self) -> &CallSlot {
        match self {
            Self::Ring(queue, slot) => &queue.calls[*slot],
            Self::Thread(thread) => thread.call(),
        }
    }

    fn wake(&self, generation: u64) {
        match self {
            Self::Ring(queue, slot) => queue.ready_call(*slot, generation),
            Self::Thread(thread) => thread.wake_caller(),
        }
    }
}

// The word of a `channel_state::Cell`: one call at a time per pending slot.
#[derive(Debug)]
pub(crate) struct CallCell(AtomicU64);

impl CallCell {
    fn load(&self) -> Cell {
        Cell::from_bits(self.0.load(Ordering::Acquire))
            .unwrap_or_else(|| panic!("a call cell held no state"))
    }

    // The state the event moved the cell from.
    fn step(&self, event: CallEvent, generation: u64) -> Result<CallState, CellRefusal> {
        let mut seen = self.0.load(Ordering::Acquire);
        loop {
            let Some(cell) = Cell::from_bits(seen) else {
                panic!("a call cell held no state");
            };
            let next = cell.next(event, generation)?;
            match self.0.compare_exchange_weak(
                seen,
                next.bits(),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(cell.state()),
                Err(now) => seen = now,
            }
        }
    }

    pub(crate) fn commit(&self, caller: Caller) {
        assert!(
            self.step(CallEvent::Commit, caller.generation).is_ok(),
            "a call committed from a cell that was not idle"
        );
    }
}

#[derive(Debug)]
pub(crate) struct CallSlot {
    cell: CallCell,
    stage: SpinLock<Leaf, Option<Stage>>,
}

impl CallSlot {
    pub(crate) fn new() -> Self {
        Self {
            cell: CallCell(AtomicU64::new(Cell::IDLE.bits())),
            stage: SpinLock::new(None),
        }
    }

    pub(crate) fn generation(&self) -> u64 {
        self.cell.load().generation()
    }

    pub(crate) fn donation(&self, generation: u64) -> Option<bool> {
        let cell = self.cell.load();
        if cell.generation() != generation {
            return None;
        }
        match cell.state() {
            CallState::Queued => Some(false),
            CallState::Delivered | CallState::Replying => Some(true),
            _ => None,
        }
    }
}

// What a caller prepaid at admission, and what its reply staged there; the descriptor lies in a
// buffer of the caller's queue.
#[derive(Debug)]
struct Stage {
    queue: QueueRef,
    buffer: u32,
    at: u64,
    room: Room,
    replied: (u16, u16),
    handles: Option<ArenaFrame>,
    earmark: Option<Earmark>,
    slots: Reservations,
}

// Reads the call's descriptor and prepays its reply: the endpoint it goes to and its stage.
fn admit(
    queue: &Queue,
    process: &mut Process<'_, '_>,
    (handle, buffer, at): (u64, u32, u64),
    message: &mut Message,
) -> Result<(Local<Endpoint>, Stage), u32> {
    let room = {
        let named = queue.buffer(buffer).ok_or(status::BAD_BUFFER)?;
        let header = header(&named, at)?;
        let room = room(&header, at, &named)?;
        read_message(&named, process.world, &header, at, message)?;
        room
    };
    let to = endpoint(process, handle, Rights::WRITE)?;
    let slots = process
        .table_ref
        .reserve_slots(room.handles)
        .map_err(|_| status::NO_HANDLE_SLOT)?;
    let (handles, earmark) = prepay(process, room.handles).ok_or(status::NO_MEMORY)?;
    let stage = Stage {
        queue: process.here,
        buffer,
        at,
        room,
        replied: (0, 0),
        handles,
        earmark,
        slots,
    };
    Ok((to, stage))
}

pub(super) fn call(
    queue: &Queue,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Option<Completion> {
    let token = submission.token;
    if submission.argument != NEVER && !crate::time::is_calibrated() {
        return Some(refuse(token, status::UNAVAILABLE));
    }
    let mut message = Message::EMPTY;
    let named = (submission.handle, submission.buffer, submission.at);
    let (to, stage) = match admit(queue, &mut process, named, &mut message) {
        Ok(admitted) => admitted,
        Err(code) => return Some(refuse(token, code)),
    };
    let deadline_ns = queue.clock().to_host_ns(submission.argument);
    let kind = PendingKind::ChannelCall {
        deadline_ns,
        ready: false,
    };
    let Some((index, entry)) = queue.park(token, kind) else {
        return Some(refuse(token, status::NO_ROOM));
    };
    let call = &queue.calls[index];
    let cell = call.cell.load();
    assert!(
        cell.state() == CallState::Idle,
        "a free pending slot held a call"
    );
    let caller = Caller {
        home: Home::Ring {
            queue: process.here,
            slot: index,
        },
        generation: cell.generation(),
    };
    *call.stage.lock_leaf() = Some(stage);
    match send(&mut process, to, &message, Some((caller, &call.cell))) {
        Ok(reader) => {
            if let Some(reader) = reader {
                reader.wake();
            }
            queue.unclaim(index, entry);
            None
        }
        Err(code) => {
            let stage = call.stage.lock_leaf().take();
            drop(stage);
            queue.unpark(index, entry);
            Some(refuse(token, code))
        }
    }
}

// The staging frame and every re-home the reply's handles could need, from the caller's arena.
fn prepay(
    process: &mut Process<'_, '_>,
    handles: u16,
) -> Option<(Option<ArenaFrame>, Option<Earmark>)> {
    if handles == 0 {
        return Some((None, None));
    }
    let frames = Endpoint::frames_for(u32::from(handles))?.checked_add(1)?;
    let mut earmark = pool::earmark(process.context, process.world.arena(), frames).ok()?;
    let staging = earmark.take(FrameKind::ArenaData)?;
    Some((Some(staging), Some(earmark)))
}

// The right is spent by a reply and by a refused claim; a refusal of the reply itself keeps it.
pub(super) fn reply(
    queue: &Queue,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Completion {
    let token = submission.token;
    let mut message = Message::EMPTY;
    if let Err(code) = queue
        .buffer(submission.buffer)
        .ok_or(status::BAD_BUFFER)
        .and_then(|buffer| {
            let header = header(&buffer, submission.at)?;
            read_message(&buffer, process.world, &header, submission.at, &mut message)
        })
    {
        return refuse(token, code);
    }
    let caller = match process.table.resolve(process.context, submission.handle) {
        Ok((ObjectRef::Reply(caller), rights)) if rights.contains(Rights::WRITE) => caller,
        Ok(_) => return refuse(token, status::DENIED),
        Err(error) => return refuse(token, unresolved(error)),
    };
    let named = message.named();
    let mut moved = NONE_MOVED;
    if let Err(code) = take(&mut process, named, &mut moved) {
        return refuse(token, code);
    }
    // Every reply right a recorded world holds answers a caller outside it.
    let claimed = match queue.replay() {
        Some(replay) => replay::replied(replay),
        None => claim(
            process.world,
            caller,
            message.bytes(),
            &mut moved,
            named.len(),
        ),
    };
    if claimed.is_ok() {
        process.table.erase(process.context, named);
    } else {
        process.table.restore(process.context, named);
    }
    if matches!(claimed, Ok(()) | Err(Unanswered::Gone)) {
        let _ = process.table.spend(process.context, submission.handle);
    }
    match claimed {
        Ok(()) => answer(token, 0),
        Err(Unanswered::Gone) => refuse(token, status::PEER_CLOSED),
        Err(Unanswered::Denied) => refuse(token, status::DENIED),
        Err(Unanswered::TooSmall(room)) => Completion {
            token,
            status: status::TOO_SMALL,
            value: u64::from(room.bytes),
            extra: u64::from(room.handles),
        },
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Unanswered {
    // The call ended or its caller is gone.
    Gone,
    // A moved handle may not enter the caller's world.
    Denied,
    // The reply exceeds the room the caller declared.
    TooSmall(Room),
}

// Claim, copy and complete in one step under at most one pin of the caller's world; the step
// moves only the cell and fills what the caller prepaid.
fn claim(
    world: &World,
    caller: Caller,
    bytes: &[u8],
    moved: &mut Moved,
    count: usize,
) -> Result<(), Unanswered> {
    let there = channel::reach(world, caller.world()).ok_or(Unanswered::Gone)?;
    if !channel::admits(&there, world.node(), moved) {
        return Err(Unanswered::Denied);
    }
    let callee = Callee::find(&there, caller).ok_or(Unanswered::Gone)?;
    let call = callee.slot();
    if call.cell.load().generation() != caller.generation {
        return Err(Unanswered::Gone);
    }
    let (queue, buffer, at, room) = call
        .stage
        .lock_leaf()
        .as_ref()
        .map(|stage| (stage.queue, stage.buffer, stage.at, stage.room))
        .ok_or(Unanswered::Gone)?;
    if bytes.len() > usize::from(room.bytes) || count > usize::from(room.handles) {
        return Err(Unanswered::TooSmall(room));
    }
    call.cell
        .step(CallEvent::Claim, caller.generation)
        .map_err(|_| Unanswered::Gone)?;
    tally::sent(world.node(), bytes.len());
    // Registered for the process's life, and the call holds the process up while it is Replying.
    let copied = bytes.is_empty()
        || there.queues.hold(queue.queue).is_some_and(|queue| {
            queue.buffer(buffer).is_some_and(|buffer| {
                usize::try_from(at).is_ok_and(|at| buffer.write(at + BYTES_AT, bytes))
            })
        });
    assert!(copied, "a reply left the room its caller declared");
    tally::received(there.node(), bytes.len());
    {
        let mut stage = call.stage.lock_leaf();
        let Some(stage) = stage.as_mut() else {
            panic!("a claimed call lost its staging");
        };
        if let Some(frame) = &mut stage.handles {
            for (slot, moved) in moved.iter_mut().take(count).enumerate() {
                channel::stage(frame, slot, moved.take(), world.node());
            }
        }
        stage.replied = (bytes.len() as u16, count as u16);
    }
    if let Home::Thread(thread) = caller.home {
        thread::replying(thread, caller.generation);
    }
    assert!(
        call.cell
            .step(CallEvent::Complete, caller.generation)
            .is_ok(),
        "a claimed reply did not complete"
    );
    callee.wake(caller.generation);
    Ok(())
}

// One transition of the caller's cell under at most one pin of its world; an outcome wakes it.
fn settle(world: &World, caller: Caller, event: CallEvent) -> bool {
    let Some(there) = channel::reach(world, caller.world()) else {
        return false;
    };
    let Some(callee) = Callee::find(&there, caller) else {
        return false;
    };
    if callee.slot().cell.step(event, caller.generation).is_err() {
        return false;
    }
    if event != CallEvent::Deliver {
        callee.wake(caller.generation);
    }
    true
}

// `false` when the caller gave up while the call was queued.
pub(crate) fn deliver(world: &World, caller: Caller) -> bool {
    settle(world, caller, CallEvent::Deliver)
}

// The endpoint that held the queued call is destroyed.
pub(crate) fn close_call(world: &World, caller: Caller) {
    settle(world, caller, CallEvent::Close);
}

// The reply right is dropped.
pub(crate) fn abandon(world: &World, caller: Caller) {
    settle(world, caller, CallEvent::Abandon);
}

fn consume(call: &CallSlot, generation: u64) -> Stage {
    let Some(stage) = call.stage.lock_leaf().take() else {
        panic!("a call ended without its staging");
    };
    assert!(
        call.cell.step(CallEvent::Consume, generation).is_ok(),
        "a call cell ran out of generations"
    );
    stage
}

// The caller's own cancel or deadline; nothing was staged, so the outcome is posted at once.
pub(super) fn end(
    queue: &Queue,
    index: usize,
    entry: Pending,
    event: CallEvent,
) -> Option<Completion> {
    let code = give_up(queue, &queue.calls[index], event)?;
    Some(refuse(entry.token, code))
}

// The caller's cancel or deadline ends a queued or delivered call at once, writing `DELIVERED`
// when the server had received it; `None` when the peer decided it first.
fn give_up(queue: &Queue, call: &CallSlot, event: CallEvent) -> Option<u32> {
    let generation = call.cell.load().generation();
    let from = call.cell.step(event, generation).ok()?;
    let stage = consume(call, generation);
    let flags = if from == CallState::Delivered {
        DELIVERED
    } else {
        0
    };
    let flagged = queue.buffer(stage.buffer).is_some_and(|buffer| {
        usize::try_from(stage.at).is_ok_and(|at| buffer.write(at + FLAGS_AT, &flags.to_le_bytes()))
    });
    assert!(flagged, "a call's descriptor left its buffer");
    Some(if event == CallEvent::Timeout {
        status::TIMED_OUT
    } else {
        status::CANCELLED
    })
}

pub(super) fn serve(
    queue: &Queue,
    mut process: Process<'_, '_>,
    index: usize,
    entry: Pending,
) -> Completion {
    let (status, bytes, handles) = outcome(queue, &mut process, &queue.calls[index]);
    Completion {
        token: entry.token,
        status,
        value: u64::from(bytes),
        extra: u64::from(handles),
    }
}

// An outcome the peer reached, taken in the caller's context: the reply's handles are installed
// from what the caller prepaid. The status, then the reply's bytes and handles on `OK`.
fn outcome(queue: &Queue, process: &mut Process<'_, '_>, call: &CallSlot) -> (u32, u16, u16) {
    let cell = call.cell.load();
    let code = match cell.state() {
        CallState::Replied => status::OK,
        CallState::Abandoned => status::ABANDONED,
        CallState::PeerClosed => status::PEER_CLOSED,
        _ => panic!("a call was readied without an outcome from its peer"),
    };
    let mut stage = consume(call, cell.generation());
    if code != status::OK {
        return (code, 0, 0);
    }
    let (bytes, handles) = stage.replied;
    let mut received = NONE_RECEIVED;
    if let Some(frame) = &mut stage.handles {
        for (slot, carried) in received.iter_mut().take(usize::from(handles)).enumerate() {
            *carried = channel::unstage(frame, slot);
        }
    }
    let installed = install(
        process,
        &mut stage.slots,
        &mut received,
        stage.earmark.as_mut(),
    );
    let installed = &installed[..usize::from(handles)];
    let described = queue
        .buffer(stage.buffer)
        .is_some_and(|buffer| describe(&buffer, stage.at, usize::from(bytes), installed, 0));
    if !described {
        return (status::BAD_BUFFER, 0, 0);
    }
    (status::OK, bytes, handles)
}

// A dying caller's call its peer already decided: the staged handles go back to their worlds.
// `None` while a reply is still being copied in.
pub(super) fn forget(
    queue: &Queue,
    world: &World,
    index: usize,
    entry: Pending,
) -> Option<Completion> {
    let call = &queue.calls[index];
    let cell = call.cell.load();
    if !cell.state().is_outcome() {
        return None;
    }
    let mut stage = consume(call, cell.generation());
    if cell.state() == CallState::Replied
        && let Some(frame) = &mut stage.handles
    {
        for slot in 0..usize::from(stage.replied.1) {
            if let Some(carried) = channel::unstage(frame, slot) {
                channel::drop_carried(world, carried);
            }
        }
    }
    drop(stage);
    Some(refuse(entry.token, status::CANCELLED))
}

impl Queue {
    // Checked against the cell under the pending lock, so a stale wake never reaches a later call.
    fn ready_call(&self, slot: usize, generation: u64) {
        {
            let mut pending = self.pending.lock_leaf();
            let current = self
                .calls
                .get(slot)
                .map(|call| call.cell.load().generation());
            let Some(Some(Pending {
                kind: PendingKind::ChannelCall { ready, .. },
                ..
            })) = pending.slots.get_mut(slot)
            else {
                return;
            };
            if current != Some(generation) {
                return;
            }
            *ready = true;
        }
        self.readied.fetch_add(1, Ordering::Release);
        self.waiters.wake_from_outside();
    }

    pub(super) fn unclaim(&self, index: usize, entry: Pending) {
        let mut pending = self.pending.lock_leaf();
        let Some(Some(current)) = pending.slots.get_mut(index) else {
            panic!("a claimed call lost its pending entry");
        };
        assert!(current.id == entry.id, "a claimed call's slot was reused");
        current.settling = false;
    }

    // A deadline that passed after the peer decided the call no longer applies. A thread that the
    // reply woke may have passed over the claimed entry and gone back to sleep, so it is woken again.
    pub(super) fn outlive(&self, index: usize, entry: Pending) {
        {
            let mut pending = self.pending.lock_leaf();
            let Some(Some(current)) = pending.slots.get_mut(index) else {
                panic!("a claimed call lost its pending entry");
            };
            assert!(current.id == entry.id, "a claimed call's slot was reused");
            if let PendingKind::ChannelCall { deadline_ns, .. } = &mut current.kind {
                *deadline_ns = NEVER;
            }
            current.settling = false;
        }
        self.readied.fetch_add(1, Ordering::Release);
        self.waiters.wake_from_outside();
    }
}

impl Queue {
    // A synchronous call: admitted as a ring call is, its cell in the calling thread's record. The
    // caller wakes a server blocked in `Receive`, then waits until its deadline or a kill.
    pub(crate) fn call_and_wait(
        &self,
        context: &mut ThreadContext,
        (here, table): (QueueRef, TableRef),
        exchange: Exchange,
    ) -> u32 {
        if let Some(code) = self.replay().and_then(Replaying::withheld) {
            return code;
        }
        if !thread::may_nest_call() {
            return status::LIMIT;
        }
        let Ok(buffer) = u32::try_from(exchange.buffer) else {
            return status::BAD_BUFFER;
        };
        if exchange.deadline != NEVER && !crate::time::is_calibrated() {
            return status::UNAVAILABLE;
        }
        let Some(me) = thread::current() else {
            return status::DEAD;
        };
        let Some((world, held)) = table.hold() else {
            return status::DEAD;
        };
        let Some(record) = me.hold_in(&world) else {
            return status::DEAD;
        };
        let call = record.call();
        let mut message = Message::EMPTY;
        let mut process = Process {
            context: &mut *context,
            world: &world,
            table: &held,
            table_ref: table,
            here,
        };
        let named = (exchange.endpoint, buffer, exchange.at);
        let (to, stage) = match admit(self, &mut process, named, &mut message) {
            Ok(admitted) => admitted,
            Err(code) => return code,
        };
        if let Some(answer) = self.call_outside(&mut process, to, exchange, (buffer, stage.room)) {
            return answer;
        }
        if !self.may_send() {
            return status::CANCELLED;
        }
        let cell = call.cell.load();
        assert!(
            cell.state() == CallState::Idle,
            "a thread's finished call left its cell in use"
        );
        let generation = cell.generation();
        let caller = Caller {
            home: Home::Thread(me),
            generation,
        };
        *call.stage.lock_leaf() = Some(stage);
        let reader = match send(&mut process, to, &message, Some((caller, &call.cell))) {
            Ok(reader) => reader,
            Err(code) => {
                drop(call.stage.lock_leaf().take());
                return code;
            }
        };
        drop(held);
        let mut handed = match reader {
            Some(Reader::Thread(sleeper)) => Some(sleeper),
            Some(ring) => {
                ring.wake();
                None
            }
            None => None,
        };
        let mut deadline = exchange.deadline;
        let decided = || call.cell.load().state().is_outcome();
        loop {
            if self.may_sleep() {
                record.wait_call(context, self.until(deadline), decided, handed.take());
            }
            self.turn(context);
            if decided() {
                break;
            }
            let dying = world::current_is_dying();
            if !dying && !self.is_past(deadline) {
                continue;
            }
            let event = if dying {
                CallEvent::Cancel
            } else {
                CallEvent::Timeout
            };
            // The peer can see the call end, so the log first holds the time that ended it.
            self.commit();
            // A peer that is copying its reply in finishes in one pinned step; that outcome stands.
            match give_up(self, call, event) {
                Some(code) => return code,
                None => deadline = NEVER,
            }
        }
        let Some((_, held)) = table.hold() else {
            return status::DEAD;
        };
        let mut process = Process {
            context,
            world: &world,
            table: &held,
            table_ref: table,
            here,
        };
        outcome(self, &mut process, call).0
    }

    // A deadline in the world's time as host time, which holds only until the next record or wait.
    fn until(&self, deadline: u64) -> Option<u64> {
        (deadline != NEVER).then(|| self.clock().to_host_ns(deadline))
    }

    fn is_past(&self, deadline: u64) -> bool {
        self.until(deadline)
            .is_some_and(|deadline| !crate::time::is_calibrated() || self.decision_ns() >= deadline)
    }

    // A call whose peer is the log: nothing is sent, and the outcome is the one the log holds next.
    // `None` where the call has a peer to go to, which it gets when a taken over log ends inside it.
    // Past its deadline it is not sent again: a server may have seen it end, and may have taken it.
    fn call_outside(
        &self,
        process: &mut Process<'_, '_>,
        to: Local<Endpoint>,
        exchange: Exchange,
        (buffer, room): (u32, Room),
    ) -> Option<u32> {
        let mut replay = self.outside(to)?;
        loop {
            if let Some(supplied) = replay.supplied().filter(|supplied| {
                supplied.status != status::TIMED_OUT || self.is_past(exchange.deadline)
            }) {
                let Some(named) = self.buffer(buffer) else {
                    return Some(status::BAD_BUFFER);
                };
                let named = (&named, exchange.at);
                return Some(replay::answer_call(replay, supplied, room, named));
            }
            if world::current_is_dying() {
                return Some(status::CANCELLED);
            }
            self.turn(process.context);
            match self.outside(to) {
                Some(next) => replay = next,
                None => break,
            }
        }
        self.is_past(exchange.deadline).then(|| {
            self.flag(buffer, exchange.at, DELIVERED);
            status::TIMED_OUT
        })
    }

    // Reads the endpoint's head message into the descriptor, or waits for one until the deadline,
    // armed on the endpoint where a caller can hand this thread the processor. A woken read that
    // does not take the head message passes the wake on.
    pub(crate) fn receive(
        &self,
        context: &mut ThreadContext,
        (here, table): (QueueRef, TableRef),
        exchange: Exchange,
    ) -> u32 {
        let Ok(buffer) = u32::try_from(exchange.buffer) else {
            return status::BAD_BUFFER;
        };
        if exchange.deadline != NEVER && !crate::time::is_calibrated() {
            return status::UNAVAILABLE;
        }
        let submission = Submission {
            buffer,
            at: exchange.at,
            ..Submission::about(Opcode::ChannelRead, 0, exchange.endpoint, 0)
        };
        let mut woken = false;
        loop {
            let Some((world, held)) = table.hold() else {
                return status::DEAD;
            };
            let mut process = Process {
                context: &mut *context,
                world: &world,
                table: &held,
                table_ref: table,
                here,
            };
            let mut delivered = None;
            if let Some(read) = attempt(self, &mut process, &submission, &mut delivered) {
                if read.status != status::OK
                    && woken
                    && let Ok(endpoint) = endpoint(&mut process, exchange.endpoint, Rights::READ)
                {
                    channel::pass(&world, endpoint);
                }
                if read.status == status::TOO_SMALL {
                    self.describe_size(buffer, exchange.at, read);
                }
                let call = delivered.and_then(|caller| match caller.home {
                    Home::Thread(thread) => Some((thread, caller.generation)),
                    Home::Ring { .. } => None,
                });
                drop(held);
                drop(world);
                thread::received_call(context, call);
                return read.status;
            }
            if world::current_is_dying() {
                return status::CANCELLED;
            }
            if self.is_past(exchange.deadline) {
                return status::TIMED_OUT;
            }
            let endpoint = match endpoint(&mut process, exchange.endpoint, Rights::READ) {
                Ok(endpoint) => endpoint,
                Err(code) => return code,
            };
            drop(held);
            if let Some(replay) = self.replay() {
                // Armed for its refusal alone, since a replay does not sleep.
                let reader = Reader::Ring {
                    queue: here,
                    slot: 0,
                    id: 0,
                };
                if replay.outside() != Some(endpoint) {
                    match channel::arm(&world, endpoint, reader) {
                        Ok(()) => {
                            channel::unarm(&world, endpoint, reader);
                        }
                        // The deadline may have come first, and then the log holds a time here.
                        Err(ArmRefusal::Full) if replay.returns() => return status::NO_ROOM,
                        Err(ArmRefusal::Readable | ArmRefusal::Full) => {}
                    }
                }
                self.turn(context);
                continue;
            }
            self.commit();
            let mut full = false;
            let sleeper = thread::wait_armed(context, self.until(exchange.deadline), |sleeper| {
                match channel::arm(&world, endpoint, Reader::Thread(sleeper)) {
                    Ok(()) => true,
                    Err(ArmRefusal::Readable) => false,
                    Err(ArmRefusal::Full) => {
                        full = true;
                        false
                    }
                }
            });
            if full {
                return status::NO_ROOM;
            }
            woken = sleeper
                .is_some_and(|sleeper| !channel::unarm(&world, endpoint, Reader::Thread(sleeper)));
            self.turn(context);
        }
    }

    // A reply, then a receive into the same descriptor; a refused reply leaves `REPLY_REFUSED` in
    // the descriptor the receive wrote.
    pub(crate) fn reply_receive(
        &self,
        context: &mut ThreadContext,
        (here, table): (QueueRef, TableRef),
        right: u64,
        exchange: Exchange,
    ) -> u32 {
        let Ok(buffer) = u32::try_from(exchange.buffer) else {
            return status::BAD_BUFFER;
        };
        if !self.may_send() {
            return status::CANCELLED;
        }
        let Some((world, held)) = table.hold() else {
            return status::DEAD;
        };
        let process = Process {
            context: &mut *context,
            world: &world,
            table: &held,
            table_ref: table,
            here,
        };
        let submission = Submission {
            buffer,
            at: exchange.at,
            ..Submission::about(Opcode::Reply, 0, right, 0)
        };
        let replied = reply(self, process, submission).status;
        if let Some(recording) = self.recording {
            recording.record(Kind::Reply, &replied.to_le_bytes(), None);
        }
        drop(held);
        drop(world);
        let received = self.receive(context, (here, table), exchange);
        if replied != status::OK {
            self.flag(buffer, exchange.at, REPLY_REFUSED);
        }
        received
    }

    // A synchronous read returns only its status, so a message too large leaves its size in the
    // descriptor's counts.
    fn describe_size(&self, buffer: u32, at: u64, read: Completion) {
        if let Some(buffer) = self.buffer(buffer)
            && let Ok(at) = usize::try_from(at)
        {
            let mut counts = [0u8; 8];
            counts[..4].copy_from_slice(&(read.value as u32).to_le_bytes());
            counts[4..].copy_from_slice(&(read.extra as u32).to_le_bytes());
            buffer.write(at + BYTES, &counts);
        }
    }

    // Only into a descriptor whose header validates, so an `at` the program chose stays in bounds.
    fn flag(&self, buffer: u32, at: u64, flags: u32) {
        if let Some(buffer) = self.buffer(buffer)
            && header(&buffer, at).is_ok()
            && let Some(at) = usize::try_from(at)
                .ok()
                .and_then(|at| at.checked_add(FLAGS_AT))
        {
            buffer.write(at, &flags.to_le_bytes());
        }
    }
}
