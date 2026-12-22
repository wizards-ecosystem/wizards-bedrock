use native_abi::Rights;
use native_abi::limits::{MESSAGE_BYTES, MESSAGE_HANDLES};
use native_abi::message::{
    BYTE_CAPACITY, BYTES, BYTES_AT, ENTRIES_AT, ENTRY_BYTES, FLAGS_AT, HANDLE_CAPACITY, HANDLES,
    REPLY, VERSION, VERSION_AT,
};
use native_abi::ring::{Completion, Submission, status};
use wost::mm::pool;

use super::call::{self, CallCell, Caller};
use super::{
    Buffer, Pending, PendingKind, Process, Queue, QueueRef, answer, refuse, replay, unresolved,
};
use crate::arena::Local;
use crate::channel::{
    self, ArmRefusal, Endpoint, Head, Moved, NONE_MOVED, NONE_RECEIVED, RIGHTS, Reader, Received,
    WriteRefusal,
};
use crate::handle::{HandleError, Reservations};
use crate::object::ObjectRef;
use crate::policy::{Allowed, Site};
use crate::world::recording::Replaying;
use crate::world::{World, recording, tally};

const HEADER: usize = ENTRIES_AT;

pub(super) fn create(process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let (Ok(first_slot), Ok(second_slot)) = (
        process.table_ref.reserve_slot(),
        process.table_ref.reserve_slot(),
    ) else {
        return refuse(token, status::NO_HANDLE_SLOT);
    };
    let Some(frames) = Endpoint::frames_for(2) else {
        return refuse(token, status::NO_MEMORY);
    };
    let Ok(mut earmark) = pool::earmark(process.context, process.world.arena(), frames) else {
        return refuse(token, status::NO_MEMORY);
    };
    let Some((first, second)) = channel::create(&mut earmark, process.world) else {
        return refuse(token, status::NO_MEMORY);
    };
    drop(earmark);
    let installed = [(first, first_slot), (second, second_slot)].map(|(endpoint, slot)| {
        let object = ObjectRef::Endpoint(endpoint);
        slot.install(process.context, object, Allowed::minted(RIGHTS))
            .map_err(|_| object.release(process.world))
    });
    match installed {
        [Ok(first), Ok(second)] => Completion {
            token,
            status: status::OK,
            value: first,
            extra: second,
        },
        [first, second] => {
            for handle in [first, second].into_iter().flatten() {
                let _ = process.table.close(process.context, process.world, handle);
            }
            refuse(token, status::BAD_HANDLE)
        }
    }
}

fn read_bytes(buffer: &Buffer<'_>, at: u64, into: &mut [u8]) -> bool {
    into.is_empty() || usize::try_from(at).is_ok_and(|at| buffer.read(at, into))
}

fn word(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

pub(super) fn header(buffer: &Buffer<'_>, at: u64) -> Result<[u8; HEADER], u32> {
    let mut header = [0; HEADER];
    if !at.is_multiple_of(8) || !read_bytes(buffer, at, &mut header) {
        return Err(status::BAD_BUFFER);
    }
    if word(&header, VERSION_AT) != VERSION || word(&header, FLAGS_AT) != 0 {
        return Err(status::DENIED);
    }
    Ok(header)
}

pub(super) fn endpoint(
    process: &mut Process<'_, '_>,
    handle: u64,
    right: Rights,
) -> Result<Local<Endpoint>, u32> {
    match process.table.resolve(process.context, handle) {
        Ok((ObjectRef::Endpoint(endpoint), rights)) if rights.contains(right) => Ok(endpoint),
        Ok(_) => Err(status::DENIED),
        Err(error) => Err(unresolved(error)),
    }
}

// A message a program wrote: its bytes and the handles it names to move.
pub(super) struct Message {
    bytes: [u8; MESSAGE_BYTES as usize],
    length: usize,
    named: [(u64, Rights); MESSAGE_HANDLES as usize],
    count: usize,
}

impl Message {
    pub(super) const EMPTY: Self = Self {
        bytes: [0; MESSAGE_BYTES as usize],
        length: 0,
        named: [(0, Rights::NONE); MESSAGE_HANDLES as usize],
        count: 0,
    };

    pub(super) fn bytes(&self) -> &[u8] {
        &self.bytes[..self.length]
    }

    pub(super) fn named(&self) -> &[(u64, Rights)] {
        &self.named[..self.count]
    }
}

// Read into the caller's message, so a debug build keeps one copy of it on the stack.
pub(super) fn read_message(
    buffer: &Buffer<'_>,
    world: &World,
    header: &[u8; HEADER],
    at: u64,
    message: &mut Message,
) -> Result<(), u32> {
    let (length, count) = (word(header, BYTES), word(header, HANDLES));
    if length > MESSAGE_BYTES || count > MESSAGE_HANDLES {
        return Err(status::LIMIT);
    }
    if count > 0 && !recording::admits_authority(world) {
        return Err(status::DENIED);
    }
    message.length = length as usize;
    message.count = count as usize;
    let mut entries = [0; MESSAGE_HANDLES as usize * ENTRY_BYTES];
    let entries = &mut entries[..message.count * ENTRY_BYTES];
    if !read_bytes(buffer, at + HEADER as u64, entries)
        || !read_bytes(
            buffer,
            at + BYTES_AT as u64,
            &mut message.bytes[..message.length],
        )
    {
        return Err(status::BAD_BUFFER);
    }
    for (slot, entry) in message
        .named
        .iter_mut()
        .zip(entries.chunks_exact(ENTRY_BYTES))
    {
        let mut handle = [0; 8];
        handle.copy_from_slice(&entry[..8]);
        let Some(rights) = Rights::from_bits(word(entry, 8)).filter(|_| word(entry, 12) == 0)
        else {
            return Err(status::DENIED);
        };
        *slot = (u64::from_le_bytes(handle), rights);
    }
    Ok(())
}

pub(super) fn write(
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
    let from = match endpoint(&mut process, submission.handle, Rights::WRITE) {
        Ok(endpoint) => endpoint,
        Err(code) => return refuse(token, code),
    };
    if let Some(replay) = queue.outside(from) {
        return match replay.supplied().map(|supplied| supplied.status) {
            None | Some(status::OK) => answer(token, 0),
            Some(code) => refuse(token, code),
        };
    }
    match send(&mut process, from, &message, None) {
        Ok(reader) => {
            if let Some(reader) = reader {
                reader.wake();
            }
            answer(token, 0)
        }
        Err(code) => refuse(token, code),
    }
}

// Every handle a message or a reply names leaves the table, or none does.
pub(super) fn take(
    process: &mut Process<'_, '_>,
    named: &[(u64, Rights)],
    moved: &mut Moved,
) -> Result<(), u32> {
    process
        .table
        .take(process.context, (process.world, Site::Send), named, moved)
        .map_err(|error| match error {
            HandleError::Refused => status::DENIED,
            _ => status::BAD_HANDLE,
        })
}

// Commits the message with the handles it names and hands back the reader to wake; a refusal
// leaves every handle in the table with its value and rights.
pub(super) fn send(
    process: &mut Process<'_, '_>,
    from: Local<Endpoint>,
    message: &Message,
    call: Option<(Caller, &CallCell)>,
) -> Result<Option<Reader>, u32> {
    let named = message.named();
    let mut moved = NONE_MOVED;
    take(process, named, &mut moved)?;
    match channel::write(
        process.world,
        from,
        message.bytes(),
        &mut moved,
        named.len(),
        call,
    ) {
        Ok(reader) => {
            process.table.erase(process.context, named);
            Ok(reader)
        }
        Err(refusal) => {
            process.table.restore(process.context, named);
            Err(match refusal {
                WriteRefusal::Gone => status::BAD_HANDLE,
                WriteRefusal::PeerClosed => status::PEER_CLOSED,
                WriteRefusal::Full => status::FULL,
                WriteRefusal::Denied => status::DENIED,
                WriteRefusal::Busy => status::BUSY,
            })
        }
    }
}

// The room a reader or caller declared, capped at what one message can hold.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Room {
    pub(super) bytes: u16,
    pub(super) handles: u16,
}

pub(super) fn room(header: &[u8; HEADER], at: u64, buffer: &Buffer<'_>) -> Result<Room, u32> {
    let bytes = word(header, BYTE_CAPACITY).min(MESSAGE_BYTES);
    let handles = word(header, HANDLE_CAPACITY).min(MESSAGE_HANDLES);
    let end = usize::try_from(at)
        .ok()
        .and_then(|at| at.checked_add(BYTES_AT + bytes as usize));
    if end.is_none_or(|end| end > buffer.len()) {
        return Err(status::BAD_BUFFER);
    }
    Ok(Room {
        bytes: bytes as u16,
        handles: handles as u16,
    })
}

enum Outcome {
    Done(Completion),
    Armed,
}

pub(super) fn read(
    queue: &Queue,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Option<Completion> {
    let token = submission.token;
    if let Some(completion) = attempt(queue, &mut process, &submission, &mut None) {
        return Some(completion);
    }
    let endpoint = match endpoint(&mut process, submission.handle, Rights::READ) {
        Ok(endpoint) => endpoint,
        Err(code) => return Some(refuse(token, code)),
    };
    let kind = PendingKind::ChannelRead {
        handle: submission.handle,
        buffer: submission.buffer,
        at: submission.at,
        endpoint,
        ready: false,
    };
    let Some((index, entry)) = queue.park(token, kind) else {
        return Some(refuse(token, status::NO_ROOM));
    };
    match settle(queue, process, index, entry) {
        Outcome::Armed => None,
        Outcome::Done(completion) => {
            queue.unpark(index, entry);
            Some(completion)
        }
    }
}

// A read that became ready, served in the reader's own context.
pub(super) fn serve_ready(
    queue: &Queue,
    process: Process<'_, '_>,
    index: usize,
    entry: Pending,
) -> Option<Completion> {
    match settle(queue, process, index, entry) {
        Outcome::Done(completion) => Some(completion),
        Outcome::Armed => None,
    }
}

// Reads now, or arms the parked entry; a message that lands between the two is read at once. A
// read that ends without the head message may hold a write's wake, so it passes the wake on.
fn settle(queue: &Queue, mut process: Process<'_, '_>, index: usize, entry: Pending) -> Outcome {
    let PendingKind::ChannelRead {
        handle,
        buffer,
        at,
        endpoint,
        ..
    } = entry.kind
    else {
        panic!("a channel read settled another operation");
    };
    let submission = Submission {
        buffer,
        at,
        ..Submission::about(
            native_abi::ring::Opcode::ChannelRead,
            entry.token,
            handle,
            0,
        )
    };
    let completion = loop {
        if let Some(completion) = attempt(queue, &mut process, &submission, &mut None) {
            break completion;
        }
        let reader = Reader::Ring {
            queue: process.here,
            slot: index,
            id: entry.id,
        };
        // Unclaimed before arming, so a write that readies it is never overwritten. A log arms no
        // read, so its reads stay ready for the first look after a replay went on live.
        let is_logged = queue.outside(endpoint).is_some();
        queue.rearm(index, entry, is_logged);
        if is_logged {
            return Outcome::Armed;
        }
        let armed = channel::arm(process.world, endpoint, reader);
        if armed.is_ok() || !queue.reclaim(index, entry) {
            return Outcome::Armed;
        }
        if armed == Err(ArmRefusal::Full) {
            break refuse(entry.token, status::NO_ROOM);
        }
    };
    if completion.status != status::OK {
        channel::pass(process.world, endpoint);
    }
    Outcome::Done(completion)
}

// `None` when the inbox is empty and the peer still open, so the read must wait. A call whose
// caller gave up while it was queued is discarded with its handles, and the next entry is read.
pub(super) fn attempt(
    queue: &Queue,
    process: &mut Process<'_, '_>,
    submission: &Submission,
    delivered: &mut Option<Caller>,
) -> Option<Completion> {
    let token = submission.token;
    let at = submission.at;
    let Some(buffer) = queue.buffer(submission.buffer) else {
        return Some(refuse(token, status::BAD_BUFFER));
    };
    let room = match header(&buffer, at).and_then(|header| room(&header, at, &buffer)) {
        Ok(room) => room,
        Err(code) => return Some(refuse(token, code)),
    };
    let endpoint = match endpoint(process, submission.handle, Rights::READ) {
        Ok(endpoint) => endpoint,
        Err(code) => return Some(refuse(token, code)),
    };
    if let Some(replay) = queue.outside(endpoint) {
        return supply(process, replay, token, room, (&buffer, at));
    }
    loop {
        let (bytes, handles, foreign, call) = match channel::head(process.world, endpoint) {
            Head::Gone => return Some(refuse(token, status::BAD_HANDLE)),
            Head::Empty => return None,
            Head::PeerClosed => return Some(refuse(token, status::PEER_CLOSED)),
            Head::Message {
                bytes,
                handles,
                foreign,
                call,
            } => (bytes, handles, foreign, call),
        };
        // Sent before the reader's world was recorded, so no sender could be refused.
        if handles > 0 && !recording::admits_authority(process.world) {
            return Some(refuse(token, status::DENIED));
        }
        if bytes > room.bytes || handles > room.handles {
            return Some(Completion {
                token,
                status: status::TOO_SMALL,
                value: u64::from(bytes),
                extra: u64::from(handles),
            });
        }
        // The reader's world pays for every moved endpoint that comes from another world.
        let mut earmark = None;
        if foreign > 0 {
            let frames = Endpoint::frames_for(u32::from(foreign));
            match frames.map(|frames| pool::earmark(process.context, process.world.arena(), frames))
            {
                Some(Ok(taken)) => earmark = Some(taken),
                Some(Err(_)) | None => return Some(refuse(token, status::NO_MEMORY)),
            }
        }
        let Ok(mut slots) = process.table_ref.reserve_slots(handles + u16::from(call)) else {
            return Some(refuse(token, status::NO_HANDLE_SLOT));
        };
        let mut payload = [0; MESSAGE_BYTES as usize];
        let mut received = NONE_RECEIVED;
        let Some((bytes, handles, caller)) = channel::take(
            process.world,
            endpoint,
            (room.bytes, handles, foreign, call),
            &mut payload,
            &mut received,
        ) else {
            continue;
        };
        if let Some(caller) = caller
            && !call::deliver(process.world, caller)
        {
            for carried in received.into_iter().flatten() {
                channel::drop_carried(process.world, carried);
            }
            continue;
        }
        let installed = install(process, &mut slots, &mut received, earmark.as_mut());
        let reply = caller.map_or(0, |caller| mint(process, &mut slots, caller));
        if !deliver(
            &buffer,
            at,
            &payload[..usize::from(bytes)],
            &installed[..usize::from(handles)],
            reply,
        ) {
            return Some(refuse(token, status::BAD_BUFFER));
        }
        tally::received(process.world.node(), usize::from(bytes));
        *delivered = caller;
        return Some(Completion {
            token,
            status: status::OK,
            value: u64::from(bytes),
            extra: u64::from(handles),
        });
    }
}

// As `attempt`, for an endpoint whose peer is the log: `None` while the log holds no answer.
fn supply(
    process: &mut Process<'_, '_>,
    replay: Replaying,
    token: u32,
    room: Room,
    (buffer, at): (&Buffer<'_>, u64),
) -> Option<Completion> {
    let supplied = replay
        .supplied()
        .filter(|supplied| supplied.status != status::TIMED_OUT)?;
    if supplied.status != status::OK {
        return Some(Completion {
            token,
            status: supplied.status,
            value: supplied.value,
            extra: supplied.extra,
        });
    }
    let Ok(mut slots) = process.table_ref.reserve_slots(u16::from(supplied.is_call)) else {
        return Some(refuse(token, status::NO_HANDLE_SLOT));
    };
    if !replay::copy_in(replay, supplied, room, (buffer, at)) {
        return Some(refuse(token, status::BAD_BUFFER));
    }
    let reply = if supplied.is_call {
        let caller = Caller::outside(process.here);
        mint(process, &mut slots, caller)
    } else {
        0
    };
    if !describe(buffer, at, supplied.bytes, &[], reply) {
        return Some(refuse(token, status::BAD_BUFFER));
    }
    Some(answer(token, supplied.bytes as u64))
}

// The right to answer a received call, in the slot its read reserved; a right no slot takes, or
// that the policy of a world the call was carried into refuses, is dropped, which abandons the call.
fn mint(process: &mut Process<'_, '_>, slots: &mut Reservations, caller: Caller) -> u64 {
    let right = ObjectRef::Reply(caller);
    match slots
        .next()
        .zip(call::right(process.world, caller))
        .map(|(slot, allowed)| slot.install(process.context, right, allowed))
    {
        Some(Ok(handle)) => handle,
        Some(Err(_)) | None => {
            right.release(process.world);
            0
        }
    }
}

pub(super) fn install(
    process: &mut Process<'_, '_>,
    slots: &mut Reservations,
    received: &mut Received,
    mut earmark: Option<&mut pool::Earmark>,
) -> [(u64, Rights); MESSAGE_HANDLES as usize] {
    let mut installed = [(0, Rights::NONE); MESSAGE_HANDLES as usize];
    for (carried, out) in received.iter_mut().zip(&mut installed) {
        let Some(carried) = carried.take() else {
            continue;
        };
        let allowed = Allowed::admitted(&carried);
        let object = channel::arrive(earmark.as_deref_mut(), process.world, carried);
        let rights = carried.rights;
        match slots
            .next()
            .map(|slot| slot.install(process.context, object, allowed))
        {
            Some(Ok(handle)) => *out = (handle, rights),
            Some(Err(_)) | None => object.release(process.world),
        }
    }
    installed
}

fn deliver(
    buffer: &Buffer<'_>,
    at: u64,
    payload: &[u8],
    handles: &[(u64, Rights)],
    reply: u64,
) -> bool {
    usize::try_from(at).is_ok_and(|start| {
        describe(buffer, at, payload.len(), handles, reply)
            && buffer.write(start + BYTES_AT, payload)
    })
}

// The counts, the reply right and each installed handle, around bytes already in place.
pub(super) fn describe(
    buffer: &Buffer<'_>,
    at: u64,
    bytes: usize,
    handles: &[(u64, Rights)],
    reply: u64,
) -> bool {
    let Ok(at) = usize::try_from(at) else {
        return false;
    };
    let mut header = [0u8; HEADER];
    header[BYTES..BYTES + 4].copy_from_slice(&(bytes as u32).to_le_bytes());
    header[HANDLES..HANDLES + 4].copy_from_slice(&(handles.len() as u32).to_le_bytes());
    let mut written = buffer.write(at + BYTES, &header[BYTES..HANDLES + 4])
        && buffer.write(at + REPLY, &reply.to_le_bytes());
    for (index, (handle, rights)) in handles.iter().enumerate() {
        let mut entry = [0u8; ENTRY_BYTES];
        entry[..8].copy_from_slice(&handle.to_le_bytes());
        entry[8..12].copy_from_slice(&rights.bits().to_le_bytes());
        written &= buffer.write(at + ENTRIES_AT + index * ENTRY_BYTES, &entry);
    }
    written
}

impl QueueRef {
    // A write made this reader's endpoint readable; the reader reads at its next ring wait.
    pub(crate) fn ready(self, slot: usize, reader: u64) {
        let Some(queue) = self.hold() else {
            return;
        };
        {
            let mut pending = queue.pending.lock_leaf();
            let Some(Some(Pending {
                id,
                kind: PendingKind::ChannelRead { ready, .. },
                ..
            })) = pending.slots.get_mut(slot)
            else {
                return;
            };
            if *id != reader {
                return;
            }
            *ready = true;
        }
        queue
            .readied
            .fetch_add(1, core::sync::atomic::Ordering::Release);
        queue.waiters.wake_from_outside();
    }
}

impl Queue {
    // Claimed from the start, so no other path settles it while its read is attempted.
    pub(super) fn park(&self, token: u32, kind: PendingKind) -> Option<(usize, Pending)> {
        let mut pending = self.pending.lock_leaf();
        let (index, entry) = pending.insert(token, kind)?;
        let claimed = Pending {
            settling: true,
            ..entry
        };
        pending.slots[index] = Some(claimed);
        Some((index, claimed))
    }

    pub(super) fn unpark(&self, index: usize, entry: Pending) {
        let mut pending = self.pending.lock_leaf();
        assert!(
            pending.slots[index].is_some_and(|current| current.id == entry.id),
            "a parked read lost its pending entry"
        );
        pending.slots[index] = None;
    }

    // The read of an outside endpoint that a replay's log completes next.
    pub(super) fn supplied_read(&self) -> Option<u64> {
        let index = self.replay()?.completed_slot()?;
        let entry = (*self.pending.lock_leaf().slots.get(index)?)?;
        match entry.kind {
            PendingKind::ChannelRead { endpoint, .. } => {
                self.outside(endpoint).is_some().then_some(entry.id)
            }
            _ => None,
        }
    }

    fn rearm(&self, index: usize, entry: Pending, is_ready: bool) {
        let mut pending = self.pending.lock_leaf();
        let Some(Some(current)) = pending.slots.get_mut(index) else {
            panic!("an armed read lost its pending entry");
        };
        assert!(current.id == entry.id, "an armed read's slot was reused");
        current.settling = false;
        if let PendingKind::ChannelRead { ready, .. } = &mut current.kind {
            *ready = is_ready;
        }
    }

    // `false` when another path claimed the entry since it was armed.
    fn reclaim(&self, index: usize, entry: Pending) -> bool {
        let mut pending = self.pending.lock_leaf();
        match pending.slots.get_mut(index) {
            Some(Some(current)) if current.id == entry.id && !current.settling => {
                current.settling = true;
                true
            }
            _ => false,
        }
    }

    // A settled read that was still armed leaves its endpoint's readers.
    pub(super) fn disarm(here: QueueRef, index: usize, entry: Pending) {
        let PendingKind::ChannelRead { endpoint, .. } = entry.kind else {
            return;
        };
        if let Some(world) = crate::world::registry::hold(here.world) {
            let reader = Reader::Ring {
                queue: here,
                slot: index,
                id: entry.id,
            };
            channel::disarm(&world, endpoint, reader);
        }
    }
}
