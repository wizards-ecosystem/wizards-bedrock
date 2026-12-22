use native_abi::ring::{Opcode, Submission, flags};
use native_abi::{PAGE_BYTES, Rights};
use net_core::connection::{End, Status};
use net_core::stack::{Connection, Handle, Stack};
use packet_ring::{Consumer, Producer};
use socket_abi::{
    AREAS, Area, EVENTS, Event, GREETING, MESSAGE_BYTES, Malformed, REQUESTS, Refusal, Request,
    SESSION_BYTES, TEXT_BYTES, Text,
};
use witness_rt::SharedMemory;

use crate::boot_program::Failure;
use crate::network_link::{self, Shared, broken, consumer, producer};
use crate::network_poll::poll_packet;
use crate::network_share::{REQUEST, Share};
use crate::network_sockets::{Sockets, System, Turn, stale};
use crate::packet::send_packet;

// Each area sends in one step of a turn, and receives or closes in the next.
const STEPS: usize = 2 * AREAS;
const PAGES: u32 = SESSION_BYTES.div_ceil(PAGE_BYTES) as u32;
pub(super) const SPAN: u64 = PAGES as u64 * PAGE_BYTES as u64;

pub(super) fn malformed(_: Malformed) -> Failure {
    Failure::Child
}

// Maps the session object and answers a view of it.
pub(super) fn map_object(
    session: &mut crate::boot_program::Session,
    memory: u64,
    base: u64,
) -> Result<SharedMemory, Failure> {
    session.map(0, memory, base, PAGES, flags::MAP_WRITE)?;
    SharedMemory::mapped(base, SESSION_BYTES).ok_or(Failure::Child)
}

struct Stream {
    connection: Handle<Connection>,
    // The program sends no more bytes.
    finished: bool,
    closing: bool,
    // The last thing told about the end of what the peer sends.
    told: Option<Text>,
}

struct Slot {
    outbound: Consumer<Shared>,
    inbound: Producer<Shared>,
    stream: Option<Stream>,
    // The last pass ended for want of a message from the program, or of room to give it one.
    drained: bool,
    blocked: bool,
}

// The stack's side of one session. An error in any call ends the session and nothing else.
pub(super) struct Attachment {
    channel: u64,
    base: u64,
    // Zero until the program has answered the greeting.
    event: u64,
    requests: Consumer<Shared>,
    events: Producer<Shared>,
    slots: [Slot; AREAS],
    share: Share,
    // The step a turn starts with: the first one that the last turn had no credit for.
    first: usize,
    pub(super) wake: bool,
}

impl Attachment {
    // Makes the session object and offers it to the program at the other end of `channel`.
    pub(super) fn open(system: &mut System, channel: u64, base: u64) -> Result<Self, Failure> {
        let memory = system
            .session
            .submit(Submission {
                second: 1,
                flags: flags::SHAREABLE,
                ..Submission::simple(Opcode::MemoryCreate, 0, PAGES.into())
            })?
            .value;
        let object = match map_object(&mut system.session, memory, base) {
            Ok(object) => object,
            Err(failure) => {
                system.close(memory)?;
                return Err(failure);
            }
        };
        if let Err(failure) = greet(system, channel, memory) {
            system.close(memory)?;
            unmap(system, base)?;
            return Err(failure);
        }
        Ok(Self {
            channel,
            base,
            event: 0,
            requests: consumer(&object, REQUESTS),
            events: producer(&object, EVENTS),
            slots: Area::ALL.map(|area| Slot {
                outbound: consumer(&object, area.outbound()),
                inbound: producer(&object, area.inbound()),
                stream: None,
                drained: false,
                blocked: false,
            }),
            share: Share::default(),
            first: 0,
            wake: false,
        })
    }

    // Takes the program's greeting, if it has come.
    pub(super) fn listen_for_greeting(&mut self, system: &mut System) -> Result<(), Failure> {
        if self.event != 0 {
            return Ok(());
        }
        let greeting = poll_packet(&mut system.session, &mut system.data, self.channel)?;
        if let Some((bytes, [event])) = greeting {
            self.event = event;
            if bytes != GREETING {
                return Err(Failure::Child);
            }
            network_link::raise(event)?;
        }
        Ok(())
    }

    // Ends the session. What it has not sent is lost, so its connections are reset.
    pub(super) fn end(self, stack: &mut Stack, system: &mut System) -> Result<(), Failure> {
        for stream in self.slots.into_iter().filter_map(|slot| slot.stream) {
            stack.abort(stream.connection).map_err(stale)?;
        }
        unmap(system, self.base)?;
        system.close(self.channel)?;
        if self.event != 0 {
            system.close(self.event)?;
        }
        Ok(())
    }

    // One turn: moves what can move now and the credit allows, and answers whether anything did.
    pub(super) fn serve(
        &mut self,
        sockets: &mut Sockets,
        turn: &mut Turn<'_>,
    ) -> Result<bool, Failure> {
        if self.event == 0 {
            return Ok(false);
        }
        let mut moved = false;
        let mut bytes = [0; MESSAGE_BYTES];
        self.share.begin();
        while !self.share.is_spent()
            && self.events.has_room().map_err(broken)?
            && let Some(message) = self.requests.pop(&mut bytes).map_err(broken)?
        {
            moved = true;
            self.share.charge(REQUEST);
            let request =
                Request::decode(message.kind, &bytes[..message.length]).map_err(malformed)?;
            if let Some(event) = self.answer(request, sockets, turn)? {
                self.tell(event)?;
            }
        }
        self.wake |= self.requests.release();
        let first = self.first;
        for step in (first..STEPS).chain(0..first) {
            if self.share.is_spent() {
                self.first = step;
                break;
            }
            let area = Area::ALL[step / 2];
            let slot = &mut self.slots[step / 2];
            let Some(stream) = &mut slot.stream else {
                continue;
            };
            if step % 2 == 0 {
                moved |= stream.send(
                    &mut slot.outbound,
                    &mut slot.drained,
                    &mut self.share,
                    &mut sockets.stack,
                    turn,
                )?;
                self.wake |= slot.outbound.release();
            } else if !stream.closing {
                moved |= stream.receive(
                    &mut slot.inbound,
                    &mut slot.blocked,
                    &mut self.share,
                    &mut sockets.stack,
                    turn,
                )?;
                self.wake |= slot.inbound.publish();
            } else if slot.drained && self.events.has_room().map_err(broken)? {
                let closed = sockets.stack.close(turn.now, stream.connection);
                closed.map_err(stale)?;
                slot.stream = None;
                self.tell(Event::Closed { area })?;
                moved = true;
            }
        }
        self.share.rest();
        self.wake |= self.events.publish();
        Ok(moved)
    }

    pub(super) fn raise(&mut self) -> Result<(), Failure> {
        if core::mem::take(&mut self.wake) && self.event != 0 {
            network_link::raise(self.event)?;
        }
        Ok(())
    }

    fn answer(
        &mut self,
        request: Request,
        sockets: &mut Sockets,
        turn: &mut Turn<'_>,
    ) -> Result<Option<Event>, Failure> {
        match request {
            Request::Listen { port } => {
                let result = sockets.listen(port, self.channel, turn.system)?;
                Ok(Some(Event::Listened(result)))
            }
            Request::Adopt { area, claim } => {
                let slot = &mut self.slots[area.index()];
                if slot.stream.is_some() {
                    return Err(Failure::Child);
                }
                let Some(connection) = sockets.adopt(claim) else {
                    return Ok(Some(Event::Adopted(Err(Refusal::Claim))));
                };
                slot.stream = Some(Stream {
                    connection,
                    finished: false,
                    closing: false,
                    told: None,
                });
                slot.drained = false;
                slot.blocked = false;
                Ok(Some(Event::Adopted(Ok(()))))
            }
            Request::Close { area } => {
                let slot = &mut self.slots[area.index()];
                match &mut slot.stream {
                    Some(stream) if !stream.closing => {
                        stream.closing = true;
                        // It may have written more since the last look.
                        slot.drained = false;
                        // The program is given nothing more, so room for it is no reason to wake.
                        slot.blocked = false;
                        Ok(None)
                    }
                    _ => Err(Failure::Child),
                }
            }
        }
    }

    // The caller has seen room for it.
    fn tell(&mut self, event: Event) -> Result<(), Failure> {
        let (kind, bytes) = event.encode();
        let sent = self.events.push(kind, &bytes).map_err(broken)?;
        sent.then_some(()).ok_or(Failure::Child)
    }

    // Asks for a raise for whatever the last pass lacked, and answers whether it still lacks it.
    pub(super) fn prepare_sleep(&mut self, stack: &Stack) -> Result<bool, Failure> {
        if self.event == 0 {
            return Ok(true);
        }
        let room = self.events.has_room().map_err(broken)?;
        let mut idle = if room {
            self.requests.prepare_sleep()
        } else {
            self.events.prepare_sleep()
        }
        .map_err(broken)?;
        for slot in &mut self.slots {
            let Some(stream) = &slot.stream else {
                continue;
            };
            // A timer can end a connection after the session's turn.
            let end = stream.status(stack)?.end;
            idle &= slot.drained || end.is_none();
            idle &= stream.closing || slot.blocked || !stream.owes_failure(end);
            if slot.drained {
                // A close waits only for room to tell of it.
                idle &= !(room && stream.closing);
                idle &= slot.outbound.prepare_sleep().map_err(broken)?;
            }
            if slot.blocked {
                idle &= slot.inbound.prepare_sleep().map_err(broken)?;
            }
        }
        Ok(idle)
    }

    pub(super) fn end_sleep(&mut self) {
        self.requests.end_sleep();
        self.events.end_sleep();
        for slot in self.slots.iter_mut().filter(|slot| slot.stream.is_some()) {
            slot.outbound.end_sleep();
            slot.inbound.end_sleep();
        }
    }
}

impl Stream {
    fn status(&self, stack: &Stack) -> Result<Status, Failure> {
        let connection = stack.connection(self.connection).map_err(stale)?;
        Ok(connection.status())
    }

    fn owes_failure(&self, end: Option<End>) -> bool {
        end.is_some_and(|end| end != End::Finished) && self.told != Some(Text::Broken)
    }

    // Takes a message only when all of it fits. What follows the end of the connection is dropped.
    fn send(
        &mut self,
        ring: &mut Consumer<Shared>,
        drained: &mut bool,
        share: &mut Share,
        stack: &mut Stack,
        turn: &mut Turn<'_>,
    ) -> Result<bool, Failure> {
        let mut moved = false;
        *drained = false;
        while !share.is_spent() {
            let status = self.status(stack)?;
            let ended = status.end.is_some();
            if !ended && !self.finished && status.writable < TEXT_BYTES {
                return Ok(moved);
            }
            let Some(message) = ring.pop(turn.text).map_err(broken)? else {
                *drained = true;
                return Ok(moved);
            };
            moved = true;
            share.charge(message.length);
            match Text::decode(message.kind, message.length).map_err(malformed)? {
                Text::Bytes if !self.finished => {
                    turn.copies.from_programs.add(message.length);
                    let text = &turn.text[..message.length];
                    if !ended {
                        stack
                            .write(turn.now, self.connection, text, turn.storage)
                            .map_err(stale)?;
                    }
                }
                Text::Finish if !self.finished => {
                    self.finished = true;
                    stack.shutdown(turn.now, self.connection).map_err(stale)?;
                }
                _ => return Err(Failure::Child),
            }
        }
        Ok(moved)
    }

    // Gives the program what has arrived, then how it ended.
    fn receive(
        &mut self,
        ring: &mut Producer<Shared>,
        blocked: &mut bool,
        share: &mut Share,
        stack: &mut Stack,
        turn: &mut Turn<'_>,
    ) -> Result<bool, Failure> {
        let mut moved = false;
        *blocked = false;
        while !share.is_spent() {
            let status = self.status(stack)?;
            let text = if status.readable > 0 {
                Text::Bytes
            } else if status.peer_finished && self.told.is_none() {
                Text::Finish
            } else if self.owes_failure(status.end) {
                Text::Broken
            } else {
                return Ok(moved);
            };
            if !ring.has_room().map_err(broken)? {
                *blocked = true;
                return Ok(moved);
            }
            let mut length = 0;
            if text == Text::Bytes {
                length = stack
                    .read(self.connection, turn.text, turn.storage)
                    .map_err(stale)?;
                turn.copies.to_programs.add(length);
            } else {
                self.told = Some(text);
            }
            ring.push(text.encode(), &turn.text[..length])
                .map_err(broken)?;
            share.charge(length);
            moved = true;
        }
        Ok(moved)
    }
}

fn greet(system: &mut System, channel: u64, memory: u64) -> Result<(), Failure> {
    let event = network_link::open_event(&mut system.session)?;
    let shared = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
    let sent = send_packet(
        &mut system.session,
        &mut system.data,
        channel,
        &GREETING,
        &[(memory, shared), (event, Rights::WRITE)],
    );
    if sent.is_err() {
        system.close(event)?;
    }
    sent
}

fn unmap(system: &mut System, base: u64) -> Result<(), Failure> {
    system
        .session
        .submit(Submission {
            argument: base,
            length: PAGES,
            ..Submission::simple(Opcode::Unmap, 0, 0)
        })
        .map(|_| ())
}
