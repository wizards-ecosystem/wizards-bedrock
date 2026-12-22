use core::ops::Deref;
use core::sync::atomic::Ordering;

use channel_state::{BYTES, DESCRIPTORS, HANDLES, Inbox, Receivers, Span};
use native_abi::Rights;
use native_abi::limits::{MESSAGE_BYTES, MESSAGE_HANDLES};
use world_tree::{Admission, NodeRef, WorldState};
use wost::mm::pool::{ArenaFrame, Earmark, FrameKind};
use wost::mm::slab::{Hold, Refusal, Released, Removal};
use wost::sync::SpinLock;

use crate::arena::Local;
use crate::object::{ObjectRef, ObjectType, TRANSIT};
use crate::policy::{self, Derivation, Site};
use crate::queue::{self, CallCell, Caller, QueueRef};
use crate::rank;
use crate::thread::Sleeper;
use crate::world::registry::{self, Pin};
use crate::world::{EndpointPool, World, recording, tally};

const _: () = assert!(
    MESSAGE_BYTES <= BYTES as u32 && MESSAGE_HANDLES <= HANDLES as u32,
    "an inbox holds at least one message of every size the ABI admits"
);

// No `DUPLICATE`: an endpoint has one handle, so a move always carries its only reference.
pub(crate) const RIGHTS: Rights = Rights::TRANSFER.union(Rights::READ).union(Rights::WRITE);

// Records a write moves on to, by a forward or a restart from its own link, before it answers busy.
const HOPS: u32 = 4;

pub(crate) type Moved = [Option<(ObjectRef, Rights)>; MESSAGE_HANDLES as usize];

pub(crate) const NONE_MOVED: Moved = [None; MESSAGE_HANDLES as usize];

// An endpoint named across worlds: the world it lives in and its place there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Peer {
    pub(crate) world: NodeRef,
    pub(crate) endpoint: Local<Endpoint>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Link {
    Open(Peer),
    PeerClosed,
    Forwarded(Peer),
}

// A moved reference as a read takes it out, with the world whose count it holds.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Carried {
    pub(crate) object: ObjectRef,
    pub(crate) rights: Rights,
    pub(crate) origin: NodeRef,
}

pub(crate) type Received = [Option<Carried>; MESSAGE_HANDLES as usize];

pub(crate) const NONE_RECEIVED: Received = [None; MESSAGE_HANDLES as usize];

// A condemned chain with no endpoint on it.
pub(crate) const NO_ENDPOINT: u64 = u64::MAX;

// A read waiting on an endpoint.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Reader {
    // A ring read, named by its queue, slot and never-reused id.
    Ring {
        queue: QueueRef,
        slot: usize,
        id: u64,
    },
    // A thread blocked in `Receive`, which reads in its own context once woken.
    Thread(Sleeper),
}

impl Reader {
    pub(crate) fn wake(self) {
        match self {
            Self::Ring { queue, slot, id } => queue.ready(slot, id),
            Self::Thread(sleeper) => sleeper.wake(),
        }
    }
}

// The inbox is paid for by its holder's world when the endpoint is made: the record, and one
// frame for the byte ring.
#[derive(Debug)]
pub(crate) struct Endpoint {
    state: SpinLock<rank::Object, State>,
}

#[derive(Debug)]
struct State {
    link: Link,
    inbox: Inbox,
    // The byte ring, then each moved object's strong reference and its world, held until read,
    // then the caller of each descriptor that holds a call.
    bytes: ArenaFrame,
    armed: Receivers<Reader>,
    doomed: Option<Local<Endpoint>>,
    // Being re-homed: commits and relinks wait until it forwards.
    frozen: bool,
    // The transit slots a re-home refused to carry, released when this record is destroyed.
    left: u32,
}

const _: () = assert!(
    HANDLES <= u32::BITS as u16,
    "a re-home names its refused transit slots in one word"
);

const TRANSIT_AT: usize = BYTES as usize;

// A reply mark needs only its tag, rights and three caller words.
const CALL_BYTES: usize = 32;

const CALLS_AT: usize = TRANSIT_AT + HANDLES as usize * TRANSIT;

const FRAME_USED: usize = CALLS_AT + DESCRIPTORS as usize * CALL_BYTES;

const COPY_CHUNK: usize = 256;

const _: () = assert!(
    FRAME_USED <= x86_paging::PAGE_SIZE as usize && FRAME_USED.is_multiple_of(COPY_CHUNK),
    "the byte ring and the moved references share one frame"
);

fn hand(frame: &mut ArenaFrame, at: usize, moved: Option<(ObjectRef, Rights)>, origin: NodeRef) {
    let encoded = moved.map_or([0; TRANSIT], |(object, rights)| {
        object.encode(rights, origin)
    });
    assert!(
        frame.write_at(at, &encoded),
        "a transit slot left its frame"
    );
}

fn peek(frame: &ArenaFrame, at: usize) -> Option<Carried> {
    let mut encoded = [0; TRANSIT];
    assert!(
        frame.read_at(at, &mut encoded),
        "a transit slot left its frame"
    );
    let (object, rights, origin) = ObjectRef::decode(encoded)?;
    Some(Carried {
        object,
        rights,
        origin,
    })
}

const NOWHERE: NodeRef = NodeRef {
    node: 0,
    generation: 0,
};

const _: () = assert!(
    HANDLES as usize * TRANSIT <= x86_paging::PAGE_SIZE as usize,
    "a reply's staged handles fit one frame"
);

// A reply's handles wait in its caller's staging frame in the form an inbox holds them.
pub(crate) fn stage(
    frame: &mut ArenaFrame,
    slot: usize,
    moved: Option<(ObjectRef, Rights)>,
    origin: NodeRef,
) {
    hand(frame, slot * TRANSIT, moved, origin);
}

pub(crate) fn unstage(frame: &mut ArenaFrame, slot: usize) -> Option<Carried> {
    let carried = peek(frame, slot * TRANSIT);
    hand(frame, slot * TRANSIT, None, NOWHERE);
    carried
}

impl State {
    fn hand(&mut self, slot: usize, moved: Option<(ObjectRef, Rights)>, origin: NodeRef) {
        hand(&mut self.bytes, TRANSIT_AT + slot * TRANSIT, moved, origin);
    }

    fn peek(&self, slot: usize) -> Option<Carried> {
        peek(&self.bytes, TRANSIT_AT + slot * TRANSIT)
    }

    fn claim(&mut self, slot: usize) -> Option<Carried> {
        let carried = self.peek(slot);
        self.hand(slot, None, NOWHERE);
        carried
    }

    fn leftover(&mut self) -> Option<Carried> {
        if self.left == 0 {
            return None;
        }
        let slot = self.left.trailing_zeros() as usize;
        self.left &= self.left - 1;
        self.claim(slot)
    }

    fn mark(&mut self, index: u8, call: Option<Caller>) {
        let encoded = call.map_or([0; TRANSIT], |caller| {
            ObjectRef::Reply(caller).encode(Rights::NONE, NOWHERE)
        });
        assert!(
            self.bytes.write_at(
                CALLS_AT + usize::from(index) * CALL_BYTES,
                &encoded[..CALL_BYTES]
            ),
            "a call mark left its frame"
        );
    }

    fn called(&self, index: u8) -> Option<Caller> {
        let mut encoded = [0; TRANSIT];
        assert!(
            self.bytes.read_at(
                CALLS_AT + usize::from(index) * CALL_BYTES,
                &mut encoded[..CALL_BYTES]
            ),
            "a call mark left its frame"
        );
        match ObjectRef::decode(encoded) {
            Some((ObjectRef::Reply(caller), _, _)) => Some(caller),
            _ => None,
        }
    }

    // The head entry and every moved reference it holds, with its caller when it is a call.
    fn pop(&mut self, received: &mut Received) -> Option<Option<Caller>> {
        let entry = self.inbox.pop()?;
        for (at, slot) in spanned(entry.descriptor.handle_spans()).enumerate() {
            received[at] = self.claim(slot);
        }
        Some(self.called(entry.index))
    }

    // Moved endpoints of the head message that live in another world and need a new home here.
    fn foreign(&self, entry: &channel_state::Entry, here: NodeRef) -> u16 {
        spanned(entry.descriptor.handle_spans())
            .filter(|&slot| {
                self.peek(slot).is_some_and(|carried| {
                    carried.origin != here && matches!(carried.object, ObjectRef::Endpoint(_))
                })
            })
            .count() as u16
    }

    fn closed(&self) -> bool {
        !matches!(self.link, Link::Open(_))
    }

    // Re-homed or being re-homed: the endpoint left its table in a message.
    fn leaving(&self) -> bool {
        self.frozen || matches!(self.link, Link::Forwarded(_))
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum WriteRefusal {
    // The sending endpoint lost its last reference.
    Gone,
    PeerClosed,
    Full,
    // An endpoint written into its own inbox, an object that may not enter the peer's world, or a
    // call whose reply right that world's policy refuses.
    Denied,
    // The peer kept moving between worlds while the write followed it.
    Busy,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Head {
    // The endpoint lost its last reference or left its table.
    Gone,
    Empty,
    PeerClosed,
    Message {
        bytes: u16,
        handles: u16,
        foreign: u16,
        call: bool,
    },
}

// The world an operation runs for, or another world for one pinned step.
pub(crate) enum Reach<'a> {
    Own(&'a World),
    Pinned(Pin),
}

impl Deref for Reach<'_> {
    type Target = World;

    fn deref(&self) -> &World {
        match self {
            Self::Own(world) => world,
            Self::Pinned(pin) => pin,
        }
    }
}

pub(crate) fn reach(here: &World, node: NodeRef) -> Option<Reach<'_>> {
    reach_in(here, node, Admission::Live)
}

fn reach_in(here: &World, node: NodeRef, admission: Admission) -> Option<Reach<'_>> {
    if node == here.node() {
        Some(Reach::Own(here))
    } else {
        registry::pin(node, admission).map(Reach::Pinned)
    }
}

// A dying world's records stay reachable until it closes, so a forward there is still followed.
fn reach_record(here: &World, record: Peer) -> Option<Reach<'_>> {
    let there = reach_in(here, record.world, Admission::Teardown)?;
    there.endpoints.acquire(record.endpoint).ok()?;
    Some(there)
}

// One locked step on a record of any world; `None` once the record can no longer be reached.
fn visit<R>(here: &World, record: Peer, step: impl FnOnce(&mut State) -> R) -> Option<R> {
    let there = reach_record(here, record)?;
    let done = step(&mut held(&there, record.endpoint).state.lock_leaf());
    there.let_go(record.endpoint);
    Some(done)
}

impl Reach<'_> {
    fn live(&self) -> bool {
        match self {
            Self::Own(_) => true,
            Self::Pinned(pin) => pin.state() == WorldState::Live,
        }
    }

    // Only the owner destroys at once; under a pin a last reference is left to the reaper.
    fn let_go(&self, endpoint: Local<Endpoint>) {
        match self {
            Self::Own(world) => release(world, endpoint),
            Self::Pinned(pin) => release_pinned(pin, endpoint),
        }
    }
}

impl Endpoint {
    // Each endpoint made or re-homed takes one data frame and at worst opens a record page and its
    // directory path, whatever other inserts into the same pool take meanwhile.
    pub(crate) fn frames_for(endpoints: u32) -> Option<u32> {
        EndpointPool::frames_for(1)?
            .checked_add(1)?
            .checked_mul(endpoints)
    }

    fn insert(earmark: &mut Earmark, world: &World, link: Link) -> Option<Local<Self>> {
        let bytes = earmark.take(FrameKind::ArenaData)?;
        Some(Self::place(earmark, world, bytes, Inbox::EMPTY, link))
    }

    fn place(
        earmark: &mut Earmark,
        world: &World,
        bytes: ArenaFrame,
        inbox: Inbox,
        link: Link,
    ) -> Local<Self> {
        world.endpoints.insert(earmark, || Self {
            state: SpinLock::new(State {
                link,
                inbox,
                bytes,
                armed: Receivers::EMPTY,
                doomed: None,
                frozen: false,
                left: 0,
            }),
        })
    }
}

// Two endpoints in one world, each naming the other.
pub(crate) fn create(
    earmark: &mut Earmark,
    world: &World,
) -> Option<(Local<Endpoint>, Local<Endpoint>)> {
    let here = world.node();
    let first = Endpoint::insert(earmark, world, Link::PeerClosed)?;
    let Some(second) = Endpoint::insert(
        earmark,
        world,
        Link::Open(Peer {
            world: here,
            endpoint: first,
        }),
    ) else {
        release(world, first);
        return None;
    };
    held(world, first).state.lock_leaf().link = Link::Open(Peer {
        world: here,
        endpoint: second,
    });
    Some((first, second))
}

// The birth endpoint of a program: nothing is at the other end.
pub(crate) fn alone(earmark: &mut Earmark, world: &World) -> Option<Local<Endpoint>> {
    Endpoint::insert(earmark, world, Link::PeerClosed)
}

// The kernel's message into a birth endpoint no other endpoint names, its moved references held by
// the inbox; `false` when the inbox has no room, leaving `moved` with the caller.
pub(crate) fn post_alone(
    world: &World,
    endpoint: Local<Endpoint>,
    bytes: &[u8],
    moved: &mut Moved,
) -> bool {
    let count = moved.iter().flatten().count();
    let (Ok(length), Ok(handles)) = (u16::try_from(bytes.len()), u16::try_from(count)) else {
        return false;
    };
    let hold = held(world, endpoint);
    let mut state = hold.state.lock_leaf();
    assert!(
        state.link == Link::PeerClosed,
        "the kernel posted to an endpoint with a peer"
    );
    let Ok(entry) = state.inbox.push(length, handles) else {
        return false;
    };
    let mut done = 0;
    for span in entry.descriptor.byte_spans() {
        let chunk = &bytes[done..done + usize::from(span.len)];
        assert!(
            state.bytes.write_at(usize::from(span.at), chunk),
            "an inbox span left its byte ring"
        );
        done += chunk.len();
    }
    let mut taken = moved.iter_mut().filter_map(Option::take);
    for slot in spanned(entry.descriptor.handle_spans()) {
        state.hand(slot, taken.next(), world.node());
    }
    state.mark(entry.index, None);
    true
}

fn held(world: &World, endpoint: Local<Endpoint>) -> Hold<Endpoint> {
    world
        .endpoints
        .hold(endpoint)
        .unwrap_or_else(|| panic!("an endpoint went while a strong reference held it"))
}

// One locked step on an endpoint a handle named, under a reference of its own, so a close by
// another thread cannot take the record mid-step; `None` once it lost its last reference. A step
// may run with interrupts off, so a last release here leaves the destruction to the reaper.
fn named<R>(
    world: &World,
    endpoint: Local<Endpoint>,
    step: impl FnOnce(&mut State) -> R,
) -> Option<R> {
    world.endpoints.acquire(endpoint).ok()?;
    let done = step(&mut held(world, endpoint).state.lock_leaf());
    release_pinned(world, endpoint);
    Some(done)
}

enum Commit {
    Done(Option<Reader>),
    Follow(Peer),
    Frozen,
    // The record names another endpoint of this side, so the writer's own link decides.
    Elsewhere,
}

// Commits one message into the peer's inbox, following the peer's re-homes for at most `HOPS`
// records and waiting out a freeze, and hands back the oldest armed reader to wake. On a refusal
// the moved objects are still the caller's. A call's cell leaves Idle under the inbox lock, so no
// reader finds its entry before the call is queued.
pub(crate) fn write(
    world: &World,
    from: Local<Endpoint>,
    bytes: &[u8],
    moved: &mut Moved,
    count: usize,
    call: Option<(Caller, &CallCell)>,
) -> Result<Option<Reader>, WriteRefusal> {
    if world.endpoints.acquire(from).is_err() {
        return Err(WriteRefusal::Gone);
    }
    let written = write_from(world, from, (bytes, moved, count), call);
    release_pinned(world, from);
    written
}

fn write_from(
    world: &World,
    from: Local<Endpoint>,
    (bytes, moved, count): (&[u8], &mut Moved, usize),
    call: Option<(Caller, &CallCell)>,
) -> Result<Option<Reader>, WriteRefusal> {
    let me = Peer {
        world: world.node(),
        endpoint: from,
    };
    let mut start = linked(world, from)?;
    let mut to = start;
    let mut hops = 0;
    loop {
        // The peer is reached only under a reference of its own, so it cannot go mid-write.
        let committed = match reach_record(world, to) {
            Some(there) => {
                let live = there.live();
                let admitted = admit(&there, me.world, to, moved, call.map(|(caller, _)| caller));
                let committed = commit(
                    &held(&there, to.endpoint),
                    me,
                    (live, admitted),
                    (bytes, moved, count),
                    call,
                );
                there.let_go(to.endpoint);
                Some(committed?)
            }
            None => None,
        };
        to = match committed {
            Some(Commit::Done(reader)) => return Ok(reader),
            // The freeze is one pinned step on another processor, so it ends; the forward it
            // leaves is then followed.
            Some(Commit::Frozen) => {
                core::hint::spin_loop();
                continue;
            }
            Some(Commit::Follow(next)) => next,
            // A re-home moves this link before it lets the old record go, so a link that still
            // names a record gone means the peer closed.
            None => {
                let now = linked(world, from)?;
                if now == start {
                    return Err(WriteRefusal::PeerClosed);
                }
                start = now;
                now
            }
            Some(Commit::Elsewhere) => {
                start = linked(world, from)?;
                start
            }
        };
        hops += 1;
        if hops > HOPS {
            return Err(WriteRefusal::Busy);
        }
    }
}

// The record the writer's own link names; an endpoint that left its table writes nothing.
fn linked(world: &World, from: Local<Endpoint>) -> Result<Peer, WriteRefusal> {
    let hold = held(world, from);
    let state = hold.state.lock_leaf();
    match state.link {
        _ if state.leaving() => Err(WriteRefusal::Gone),
        Link::Open(peer) => Ok(peer),
        Link::PeerClosed | Link::Forwarded(_) => Err(WriteRefusal::PeerClosed),
    }
}

fn admit(
    there: &World,
    here: NodeRef,
    to: Peer,
    moved: &Moved,
    call: Option<Caller>,
) -> Result<(), WriteRefusal> {
    let own_inbox = to.world == here
        && moved
            .iter()
            .flatten()
            .any(|&(object, _)| object == ObjectRef::Endpoint(to.endpoint));
    let answerable = call.is_none_or(|caller| queue::reply_right(there, caller).is_some());
    if own_inbox || !answerable || !admits(there, here, moved) {
        Err(WriteRefusal::Denied)
    } else {
        Ok(())
    }
}

pub(crate) fn admits(there: &World, here: NodeRef, moved: &Moved) -> bool {
    let mut moved = moved.iter().flatten().peekable();
    (moved.peek().is_none() || recording::admits_authority(there))
        && moved.all(|&(object, rights)| enters(there, here, object, rights))
}

// A memory object leaves its world only when shareable and only from its owner, a world or code
// quota handle enters only that world or an ancestor, and a staged space, a process, a guest, an
// extension or the trace stays home. What may enter is then the answer of the world's policy.
fn enters(there: &World, from: NodeRef, object: ObjectRef, rights: Rights) -> bool {
    let fits = from == there.node()
        || match object {
            ObjectRef::Memory(memory) => crate::memory::shareable(from, memory),
            ObjectRef::ForeignMemory(_)
            | ObjectRef::Space(_)
            | ObjectRef::Process(_)
            | ObjectRef::Snapshot(_)
            | ObjectRef::Guest(_)
            | ObjectRef::Extension(_)
            | ObjectRef::Log(_)
            | ObjectRef::Trace
            | ObjectRef::ImageStore
            | ObjectRef::Console
            | ObjectRef::Input => false,
            ObjectRef::World(node) | ObjectRef::CodeQuota(node) => there.governs(node),
            ObjectRef::Endpoint(_)
            | ObjectRef::File(_)
            | ObjectRef::StoredImage(_)
            | ObjectRef::Directory(_)
            | ObjectRef::Reply(_)
            | ObjectRef::NetworkQueue(_)
            | ObjectRef::Event(_)
            | ObjectRef::Dead(_) => true,
        };
    let derivation = Derivation {
        site: Site::Receive,
        object,
        held: rights,
        asked: rights,
        from,
    };
    fits && policy::derive(there, derivation).is_some()
}

// Admission is checked before the record's lock, since it reads the world's own, and counts only
// where the message lands.
fn commit(
    to: &Endpoint,
    from: Peer,
    (live, admitted): (bool, Result<(), WriteRefusal>),
    (bytes, moved, count): (&[u8], &mut Moved, usize),
    call: Option<(Caller, &CallCell)>,
) -> Result<Commit, WriteRefusal> {
    let mut state = to.state.lock_leaf();
    if state.frozen {
        return Ok(Commit::Frozen);
    }
    match state.link {
        Link::Open(peer) if peer != from => return Ok(Commit::Elsewhere),
        Link::Open(_) if !live => return Err(WriteRefusal::PeerClosed),
        Link::Open(_) => admitted?,
        Link::Forwarded(next) => return Ok(Commit::Follow(next)),
        Link::PeerClosed => return Err(WriteRefusal::PeerClosed),
    }
    let (Ok(length), Ok(handles)) = (u16::try_from(bytes.len()), u16::try_from(count)) else {
        return Err(WriteRefusal::Full);
    };
    let entry = state
        .inbox
        .push(length, handles)
        .map_err(|_| WriteRefusal::Full)?;
    tally::sent(from.world, bytes.len());
    let mut done = 0;
    for span in entry.descriptor.byte_spans() {
        let chunk = &bytes[done..done + usize::from(span.len)];
        assert!(
            state.bytes.write_at(usize::from(span.at), chunk),
            "an inbox span left its byte ring"
        );
        done += chunk.len();
    }
    let mut taken = moved.iter_mut().map(Option::take);
    for slot in spanned(entry.descriptor.handle_spans()) {
        state.hand(slot, taken.next().flatten(), from.world);
    }
    state.mark(entry.index, call.map(|(caller, _)| caller));
    if let Some((caller, cell)) = call {
        cell.commit(caller);
    }
    Ok(Commit::Done(state.armed.remove(0)))
}

fn spanned(spans: [Span; 2]) -> impl Iterator<Item = usize> {
    spans
        .into_iter()
        .flat_map(|span| usize::from(span.at)..usize::from(span.at) + usize::from(span.len))
}

pub(crate) fn head(world: &World, endpoint: Local<Endpoint>) -> Head {
    named(world, endpoint, |state| match state.inbox.head() {
        _ if state.leaving() => Head::Gone,
        Some(entry) => Head::Message {
            bytes: entry.descriptor.bytes(),
            handles: entry.descriptor.handles(),
            foreign: state.foreign(&entry, world.node()),
            call: state.called(entry.index).is_some(),
        },
        None if state.closed() => Head::PeerClosed,
        None => Head::Empty,
    })
    .unwrap_or(Head::Gone)
}

#[cfg(feature = "selftest")]
pub(crate) fn queued(world: &World, endpoint: Local<Endpoint>) -> u8 {
    held(world, endpoint).state.lock_leaf().inbox.count()
}

// Some endpoint of the world has a ring read waiting on it.
#[cfg(feature = "selftest")]
pub(crate) fn ring_reading(world: &World) -> bool {
    let mut last = None;
    while let Some(endpoint) = world.endpoints.after(last) {
        last = Some(endpoint);
        let reading = world.endpoints.hold(endpoint).is_some_and(|held| {
            held.state
                .lock_leaf()
                .armed
                .slots()
                .iter()
                .any(|reader| matches!(reader, Some(Reader::Ring { .. })))
        });
        if reading {
            return true;
        }
    }
    false
}

// Pops the head message when it fits the room the reader holds, counting the moved endpoints it
// earmarked a new home for and the slot a call's reply right needs; `None` leaves it queued.
pub(crate) fn take(
    world: &World,
    endpoint: Local<Endpoint>,
    room: (u16, u16, u16, bool),
    into: &mut [u8],
    received: &mut Received,
) -> Option<(u16, u16, Option<Caller>)> {
    named(world, endpoint, |state| {
        let entry = state.inbox.head().filter(|_| !state.leaving())?;
        let (bytes, handles) = (entry.descriptor.bytes(), entry.descriptor.handles());
        if bytes > room.0
            || handles > room.1
            || state.foreign(&entry, world.node()) > room.2
            || (state.called(entry.index).is_some() && !room.3)
        {
            return None;
        }
        let mut done = 0;
        for span in entry.descriptor.byte_spans() {
            let chunk = &mut into[done..done + usize::from(span.len)];
            assert!(
                state.bytes.read_at(usize::from(span.at), chunk),
                "an inbox span left its byte ring"
            );
            done += chunk.len();
        }
        let caller = state.pop(received)?;
        Some((bytes, handles, caller))
    })
    .flatten()
}

fn copy_frame(from: &ArenaFrame, to: &mut ArenaFrame) {
    let mut chunk = [0; COPY_CHUNK];
    for at in (0..FRAME_USED).step_by(COPY_CHUNK) {
        assert!(
            from.read_at(at, &mut chunk) && to.write_at(at, &chunk),
            "an endpoint copy left its frame"
        );
    }
}

// A moved object as the reading world holds it: an endpoint of another world is copied in, and
// one whose world died in transit becomes a dead entry.
pub(crate) fn arrive(earmark: Option<&mut Earmark>, world: &World, carried: Carried) -> ObjectRef {
    if carried.origin == world.node() {
        return carried.object;
    }
    match carried.object {
        ObjectRef::Endpoint(endpoint) => earmark
            .and_then(|earmark| {
                let from = Peer {
                    world: carried.origin,
                    endpoint,
                };
                rehome(earmark, world, from)
            })
            .map_or(ObjectRef::Dead(ObjectType::Endpoint), ObjectRef::Endpoint),
        ObjectRef::Memory(memory) => crate::memory::arrive(carried.origin, memory),
        object => object,
    }
}

// A moved reference no table will hold: its count goes back to its world, and a reply right
// abandons its call.
pub(crate) fn drop_carried(world: &World, carried: Carried) {
    let mut doomed = None;
    dispose(world, carried, &mut doomed);
    if let Some(first) = doomed {
        destroy(world, first);
    }
}

// Of another world's objects only an endpoint or a memory object holds a count there.
fn dispose(world: &World, carried: Carried, doomed: &mut Option<Local<Endpoint>>) {
    match carried.object {
        ObjectRef::Reply(caller) => queue::abandon(world, caller),
        object if carried.origin == world.node() => discard(world, object, doomed),
        ObjectRef::Endpoint(moved) => {
            if let Some(origin) = registry::pin(carried.origin, Admission::Live) {
                release_pinned(&origin, moved);
            }
        }
        ObjectRef::Memory(moved) => {
            if let Some(origin) = registry::pin(carried.origin, Admission::Live) {
                crate::memory::release_pinned(&origin, moved);
            }
        }
        _ => {}
    }
}

// Copies an endpoint of another world, its record and queued contents, into this world's arena
// from the earmark, then retires the old one; `None` when the other world is no longer live. The
// old record stays frozen from the copy to the forward, inside one pin, so the copy is final.
pub(crate) fn rehome(earmark: &mut Earmark, world: &World, from: Peer) -> Option<Local<Endpoint>> {
    let bytes = home_frame(earmark);
    rehome_into(world, from, bytes, |bytes, inbox, link| {
        Endpoint::place(earmark, world, bytes, inbox, link)
    })
}

// As `rehome`, into `to`, an endpoint of this world that never had a peer or a message, which keeps
// its handle and its frame. The earmark lends a frame for the step and may be any arena's. Where the
// world closed `to` already, `from` closes with it.
pub(crate) fn connect(
    earmark: &mut Earmark,
    world: &World,
    from: Peer,
    to: Local<Endpoint>,
) -> bool {
    if world.endpoints.acquire(to).is_err() {
        if let Some(source) = registry::pin(from.world, Admission::Live) {
            release_pinned(&source, from.endpoint);
        }
        return true;
    }
    let mut lent = None;
    let moved = rehome_into(world, from, home_frame(earmark), |bytes, inbox, link| {
        let hold = held(world, to);
        let mut state = hold.state.lock_leaf();
        assert!(
            state.link == Link::PeerClosed && state.inbox.count() == 0,
            "an endpoint with a past took another one's place"
        );
        copy_frame(&bytes, &mut state.bytes);
        state.inbox = inbox;
        state.link = link;
        lent = Some(bytes);
        to
    });
    drop(lent);
    release_pinned(world, to);
    moved.is_some()
}

fn home_frame(earmark: &mut Earmark) -> ArenaFrame {
    earmark
        .take(FrameKind::ArenaData)
        .unwrap_or_else(|| panic!("a re-home outran its earmark"))
}

fn rehome_into(
    world: &World,
    from: Peer,
    mut bytes: ArenaFrame,
    place: impl FnOnce(ArenaFrame, Inbox, Link) -> Local<Endpoint>,
) -> Option<Local<Endpoint>> {
    let source = registry::pin(from.world, Admission::Live)?;
    let (inbox, link) = {
        let hold = held(&source, from.endpoint);
        let mut state = hold.state.lock_leaf();
        assert!(
            !state.frozen,
            "an endpoint in transit was re-homed twice at once"
        );
        // Checked under the record's lock, so a teardown that reads it after the kill sees the
        // freeze and unnames what it forwards.
        if source.state() != WorldState::Live {
            return None;
        }
        state.frozen = true;
        copy_frame(&state.bytes, &mut bytes);
        (state.inbox.clone(), state.link)
    };
    let refused = admit_copy(world, &mut bytes);
    let moved = place(bytes, inbox, link);
    let me = Peer {
        world: world.node(),
        endpoint: moved,
    };
    let closed = {
        let hold = held(&source, from.endpoint);
        let mut state = hold.state.lock_leaf();
        state.frozen = false;
        state.inbox = Inbox::EMPTY;
        for slot in 0..usize::from(HANDLES) {
            if refused & (1 << slot) == 0 {
                state.hand(slot, None, NOWHERE);
            }
        }
        state.left = refused;
        let closed = state.link != link;
        if let Link::Open(_) = state.link {
            state.link = Link::Forwarded(me);
        }
        closed
    };
    drop(source);
    match link {
        Link::Open(_) if closed => {
            settle_home(world, moved, link, Link::PeerClosed);
        }
        // The release below is the only point where a live world's forwarded record can lose its
        // last count, so the other side is told of the forward first.
        Link::Open(peer) => {
            repoint(world, peer, me, link);
            unname(world, from, me);
        }
        Link::PeerClosed | Link::Forwarded(_) => {}
    }
    if let Some(source) = registry::pin(from.world, Admission::Live) {
        release_pinned(&source, from.endpoint);
    }
    Some(moved)
}

// Each moved handle the copy brings into this world meets the rule a direct write meets. One that
// may not enter is dead here and stays in the old record, whose own world releases it.
fn admit_copy(world: &World, frame: &mut ArenaFrame) -> u32 {
    let mut refused = 0;
    for slot in 0..usize::from(HANDLES) {
        let at = TRANSIT_AT + slot * TRANSIT;
        if let Some(carried) = peek(frame, at)
            && !enters(world, carried.origin, carried.object, carried.rights)
        {
            let dead = ObjectRef::Dead(carried.object.kind());
            hand(frame, at, Some((dead, carried.rights)), world.node());
            refused |= 1 << slot;
        }
    }
    refused
}

// An endpoint a spawn was given and never placed goes back through its own world.
#[cfg(feature = "selftest")]
pub(crate) fn forfeit(endpoint: Peer) {
    if let Some(world) = registry::pin(endpoint.world, Admission::Live) {
        release_pinned(&world, endpoint.endpoint);
    }
}

// The new home's link moves on only from the one it was copied with, so a later step wins.
fn settle_home(world: &World, home: Local<Endpoint>, copied: Link, now: Link) -> bool {
    let hold = held(world, home);
    let mut state = hold.state.lock_leaf();
    let settled = state.link == copied;
    if settled {
        state.link = now;
    }
    settled
}

enum Repoint {
    Frozen,
    Follow(Peer),
    Done,
    Closed,
}

// The peer's current record names the new home, and the new home names it. A peer being re-homed
// is waited out, since its freeze is one pinned step that waits on nothing, and a forwarded peer
// is followed even in a dying world, whose teardown unnames it before that world closes. Only a
// peer never forwarded whose world is gone or dying closes the new home.
fn repoint(world: &World, first: Peer, home: Peer, copied: Link) {
    let mut peer = first;
    loop {
        let Some(there) = reach_record(world, peer) else {
            settle_home(world, home.endpoint, copied, Link::PeerClosed);
            return;
        };
        let step = {
            let hold = held(&there, peer.endpoint);
            let mut state = hold.state.lock_leaf();
            match state.link {
                _ if state.frozen => Repoint::Frozen,
                Link::Forwarded(to) => Repoint::Follow(to),
                Link::Open(_) if there.live() => {
                    state.link = Link::Open(home);
                    Repoint::Done
                }
                Link::Open(_) | Link::PeerClosed => Repoint::Closed,
            }
        };
        if let Repoint::Done = step {
            settle(world, &there, home, copied, peer);
        }
        there.let_go(peer.endpoint);
        drop(there);
        match step {
            Repoint::Frozen => core::hint::spin_loop(),
            // The home's link already moved; the unname after this repoint covers the other side.
            Repoint::Follow(_) if held(world, home.endpoint).state.lock_leaf().link != copied => {
                return;
            }
            Repoint::Follow(to) => peer = to,
            Repoint::Done => return,
            Repoint::Closed => {
                settle_home(world, home.endpoint, copied, Link::PeerClosed);
                return;
            }
        }
    }
}

// In the relink's pinned step, so the peer's world cannot close before the read-back: the home
// names the peer, then reads it back, and a close of the peer in between is seen here.
fn settle(world: &World, there: &World, home: Peer, copied: Link, peer: Peer) {
    if !settle_home(world, home.endpoint, copied, Link::Open(peer)) {
        return;
    }
    let link = held(there, peer.endpoint).state.lock_leaf().link;
    if link != Link::Open(home) && !matches!(link, Link::Forwarded(_)) {
        settle_home(world, home.endpoint, Link::Open(peer), Link::PeerClosed);
    }
}

// The other side's record that still names `old` names its forward `new` instead, set only from
// `old` so a later relink is never undone. One forward and one restart bound it: past them, or once
// `new` is installed, a re-home that finished has already moved every name.
fn unname(world: &World, old: Peer, new: Peer) {
    let mut start = None;
    for _ in 0..2 {
        let Some(Some(Link::Open(far))) =
            visit(world, new, |state| (!state.frozen).then_some(state.link))
        else {
            return;
        };
        if start == Some(far) {
            return;
        }
        start = Some(far);
        let mut peer = far;
        loop {
            let step = visit(world, peer, |state| match state.link {
                _ if state.frozen => Repoint::Frozen,
                Link::Forwarded(to) => Repoint::Follow(to),
                Link::Open(at) if at == old => {
                    state.link = Link::Open(new);
                    Repoint::Done
                }
                Link::Open(_) | Link::PeerClosed => Repoint::Closed,
            });
            match step {
                None if peer == far => break,
                Some(Repoint::Frozen) if peer == far => core::hint::spin_loop(),
                Some(Repoint::Follow(to)) if peer == far => peer = to,
                _ => return,
            }
        }
    }
}

// Run by a dying world's teardown while other worlds can still pin it: every forwarded record is
// unnamed, so no re-home in flight needs one of them after the world closes. A record frozen then
// was frozen while the world was live, and its forward is waited for.
pub(crate) fn unname_forwarded(world: &World) {
    let mut last = None;
    while let Some(endpoint) = world.endpoints.after(last) {
        last = Some(endpoint);
        let record = Peer {
            world: world.node(),
            endpoint,
        };
        loop {
            match visit(world, record, |state| (!state.frozen).then_some(state.link)) {
                Some(None) => core::hint::spin_loop(),
                Some(Some(Link::Forwarded(to))) => {
                    unname(world, record, to);
                    break;
                }
                Some(Some(Link::Open(_) | Link::PeerClosed)) | None => break,
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ArmRefusal {
    Readable,
    Full,
}

// Arms a reader unless a read would answer at once: a message, a closed peer, or an endpoint gone.
pub(crate) fn arm(
    world: &World,
    endpoint: Local<Endpoint>,
    reader: Reader,
) -> Result<(), ArmRefusal> {
    named(world, endpoint, |state| {
        if state.inbox.count() > 0 || state.closed() || state.leaving() {
            return Err(ArmRefusal::Readable);
        }
        state
            .armed
            .push(reader)
            .then_some(())
            .ok_or(ArmRefusal::Full)
    })
    .unwrap_or(Err(ArmRefusal::Readable))
}

fn cancel_reader(state: &mut State, reader: Reader) -> bool {
    let Some(at) = state
        .armed
        .slots()
        .iter()
        .position(|slot| *slot == Some(reader))
    else {
        return false;
    };
    state.armed.remove(at).is_some()
}

// A settled read that a write had already woken passes the wake on.
pub(crate) fn disarm(world: &World, endpoint: Local<Endpoint>, reader: Reader) {
    let next = named(world, endpoint, |state| {
        if cancel_reader(state, reader) {
            None
        } else {
            next_reader(state)
        }
    });
    if let Some(next) = next.flatten() {
        next.wake();
    }
}

// A woken reader takes itself off the endpoint; false when a writer already took it.
pub(crate) fn unarm(world: &World, endpoint: Local<Endpoint>, reader: Reader) -> bool {
    named(world, endpoint, |state| cancel_reader(state, reader)).unwrap_or(false)
}

// A read that ends without taking the head message wakes the next waiting read, so none stays
// waiting while a message is queued.
pub(crate) fn pass(world: &World, endpoint: Local<Endpoint>) {
    if let Some(next) = named(world, endpoint, next_reader).flatten() {
        next.wake();
    }
}

fn next_reader(state: &mut State) -> Option<Reader> {
    if state.inbox.count() == 0 {
        None
    } else {
        state.armed.remove(0)
    }
}

pub(crate) fn release(world: &World, endpoint: Local<Endpoint>) {
    if let Ok(Released::NowZero) | Err(Refusal::Condemned) = world.endpoints.release(endpoint) {
        destroy(world, endpoint);
    }
}

// Under a pin of its world, or for a step's own reference, an endpoint that lost its last reference
// joins that world's condemned chain, which the reaper destroys as the owner, so no pinned step
// waits on another world and no step destroys with interrupts off.
fn release_pinned(world: &World, endpoint: Local<Endpoint>) {
    if let Ok(Released::NowZero) | Err(Refusal::Condemned) = world.endpoints.release(endpoint) {
        condemn(world, endpoint);
    }
}

fn condemn(world: &World, endpoint: Local<Endpoint>) {
    let mut head = world.condemned.load(Ordering::Acquire);
    loop {
        held(world, endpoint).state.lock_leaf().doomed =
            (head != NO_ENDPOINT).then(|| Local::from_bits(head));
        match world.condemned.compare_exchange(
            head,
            endpoint.to_bits(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(now) => head = now,
        }
    }
    if head == NO_ENDPOINT {
        crate::reaper::submit_endpoints(world.node());
    }
}

fn condemned(world: &World) {
    let first = world.condemned.swap(NO_ENDPOINT, Ordering::AcqRel);
    if first != NO_ENDPOINT {
        destroy(world, Local::from_bits(first));
    }
}

// The reaper's step for a world whose endpoints lost their last reference under a pin.
pub(crate) fn collect(node: NodeRef) {
    if let Some(world) = registry::hold(node) {
        condemned(&world);
    }
}

// Iterative, since endpoints in transit can nest to any depth: each one that loses its last
// reference joins the doomed chain instead of being destroyed inside another's destruction.
fn destroy(world: &World, first: Local<Endpoint>) {
    let here = world.node();
    let mut doomed = Some(first);
    while let Some(endpoint) = doomed {
        let (link, armed) = {
            let held = held(world, endpoint);
            doomed = held.state.lock_leaf().doomed.take();
            loop {
                let mut received = NONE_RECEIVED;
                let Some(caller) = held.state.lock_leaf().pop(&mut received) else {
                    break;
                };
                if let Some(caller) = caller {
                    queue::close_call(world, caller);
                }
                for carried in received.into_iter().flatten() {
                    dispose(world, carried, &mut doomed);
                }
            }
            loop {
                let Some(carried) = held.state.lock_leaf().leftover() else {
                    break;
                };
                dispose(world, carried, &mut doomed);
            }
            let mut state = held.state.lock_leaf();
            let armed = core::mem::replace(&mut state.armed, Receivers::EMPTY);
            (core::mem::replace(&mut state.link, Link::PeerClosed), armed)
        };
        wake(armed);
        if let Link::Open(peer) = link {
            close_toward(
                world,
                peer,
                Peer {
                    world: here,
                    endpoint,
                },
                &mut doomed,
            );
        }
        match world.endpoints.remove(endpoint) {
            Ok(_) | Err(Removal::Refused(Refusal::Stale)) => {}
            Err(_) => panic!("an endpoint lost its last reference while a hold borrowed it"),
        }
    }
}

fn discard(world: &World, object: ObjectRef, doomed: &mut Option<Local<Endpoint>>) {
    let ObjectRef::Endpoint(endpoint) = object else {
        object.release(world);
        return;
    };
    if let Ok(Released::NowZero) | Err(Refusal::Condemned) = world.endpoints.release(endpoint) {
        held(world, endpoint).state.lock_leaf().doomed = doomed.replace(endpoint);
    }
}

// Closes the peer toward the closed endpoint, following one re-home of the peer: a re-home past
// that one finished after this link was taken, and its repoint finds this endpoint closed or gone.
fn close_toward(world: &World, mut peer: Peer, closed: Peer, doomed: &mut Option<Local<Endpoint>>) {
    for _ in 0..2 {
        let Some(there) = reach_record(world, peer) else {
            return;
        };
        let (armed, next) = {
            let hold = held(&there, peer.endpoint);
            let mut state = hold.state.lock_leaf();
            let next = match state.link {
                Link::Open(at) if at == closed => {
                    state.link = Link::PeerClosed;
                    None
                }
                Link::Forwarded(to) => Some(to),
                Link::Open(_) | Link::PeerClosed => None,
            };
            (core::mem::replace(&mut state.armed, Receivers::EMPTY), next)
        };
        wake(armed);
        match &there {
            Reach::Own(own) => discard(own, ObjectRef::Endpoint(peer.endpoint), doomed),
            Reach::Pinned(pin) => release_pinned(pin, peer.endpoint),
        }
        match next {
            Some(to) => peer = to,
            None => return,
        }
    }
}

fn wake(armed: Receivers<Reader>) {
    for reader in armed.slots().iter().flatten() {
        reader.wake();
    }
}

// A dead world's endpoints, those that reach each other only through their inboxes included,
// once no other world can pin it.
pub(crate) fn dissolve(world: &World) {
    condemned(world);
    while let Some(endpoint) = world.endpoints.after(None) {
        while let Ok(Released::Held) = world.endpoints.release(endpoint) {}
        destroy(world, endpoint);
    }
}
