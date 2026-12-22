use native_abi::Rights;
use native_abi::ring::{Opcode, status};
use packet_ring::{Consumer, Producer};
use socket_abi::{
    AREAS, Area, CLAIM_BYTES, Claim, EVENTS, Event, GREETING, MESSAGE_BYTES, REQUESTS, Refusal,
    Request, TEXT_BYTES, Text,
};
use witness_rt::{Data, Entry, SharedMemory};

use crate::boot_program::{Failure, Session};
use crate::network_link::{self, Shared, broken, consumer, producer};
use crate::network_poll::poll_packet;
use crate::network_session::{malformed, map_object};
use crate::packet::{read_packet, send_packet};

// The bytes that come with the end of the channel between two programs of a tenant, and with the
// listener one gives the other. The taker answers with the same.
pub(super) const PAIRED: [u8; 4] = *b"pair";
const HANDOFF: [u8; 4] = *b"port";

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Free,
    Open,
    Closing,
}

struct Slot {
    outbound: Producer<Shared>,
    inbound: Consumer<Shared>,
    state: State,
    // The last read found nothing, or the last look for room found none.
    empty: bool,
    full: bool,
}

pub(super) enum Read {
    Nothing,
    Bytes(usize),
    // The peer sends no more. The connection may still break later.
    Finished,
    Broken,
}

// What a program holds once it and the stack have greeted each other.
pub(super) struct Joined {
    pub(super) session: Session,
    pub(super) data: Data,
    pub(super) channel: u64,
    pub(super) stack: u64,
    pub(super) object: SharedMemory,
}

impl Joined {
    // Takes the session whose channel the program started with.
    fn open(entry: &Entry) -> Result<Self, Failure> {
        let session = Session::open(entry)?;
        let data = Data::take(entry).ok_or(Failure::Entry)?;
        Self::greet(session, data, entry.bootstrap_handle())
    }

    // Takes first the channel that joins the program to the other one of its tenant.
    pub(super) fn open_paired(entry: &Entry) -> Result<(Self, u64), Failure> {
        let mut session = Session::open(entry)?;
        let mut data = Data::take(entry).ok_or(Failure::Entry)?;
        let channel = entry.bootstrap_handle();
        let (PAIRED, [other]) = read_packet(&mut session, &mut data, channel)? else {
            return Err(Failure::Child);
        };
        Ok((Self::greet(session, data, channel)?, other))
    }

    fn greet(mut session: Session, mut data: Data, channel: u64) -> Result<Self, Failure> {
        let (greeting, [memory, stack]) = read_packet(&mut session, &mut data, channel)?;
        if greeting != GREETING {
            return Err(Failure::Child);
        }
        let object = map_object(&mut session, memory, SharedMemory::WINDOW.start)?;
        session.simple(Opcode::Close, memory)?;
        let event = [(network_link::open_event(&mut session)?, Rights::WRITE)];
        send_packet(&mut session, &mut data, channel, &GREETING, &event)?;
        network_link::raise(stack)?;
        Ok(Self {
            session,
            data,
            channel,
            stack,
            object,
        })
    }
}

// A program's side of its session with the stack.
pub(super) struct Client {
    session: Session,
    data: Data,
    channel: u64,
    stack: u64,
    requests: Producer<Shared>,
    events: Consumer<Shared>,
    slots: [Slot; AREAS],
    seen: u64,
}

impl Client {
    pub(super) fn open(entry: &Entry) -> Result<Self, Failure> {
        Joined::open(entry).map(Self::over)
    }

    pub(super) fn open_paired(entry: &Entry) -> Result<(Self, u64), Failure> {
        let (joined, other) = Joined::open_paired(entry)?;
        Ok((Self::over(joined), other))
    }

    fn over(joined: Joined) -> Self {
        let Joined {
            session,
            data,
            channel,
            stack,
            object,
        } = joined;
        Self {
            session,
            data,
            channel,
            stack,
            requests: producer(&object, REQUESTS),
            events: consumer(&object, EVENTS),
            slots: Area::ALL.map(|area| Slot {
                outbound: producer(&object, area.outbound()),
                inbound: consumer(&object, area.inbound()),
                state: State::Free,
                empty: false,
                full: false,
            }),
            seen: 0,
        }
    }

    // The endpoint that connections to `port` come to. Whoever holds it can accept them.
    pub(super) fn listen(&mut self, port: u16) -> Result<Result<u64, Refusal>, Failure> {
        match self.ask(Request::Listen { port })? {
            Event::Listened(Ok(())) => {}
            Event::Listened(Err(refusal)) => return Ok(Err(refusal)),
            _ => return Err(Failure::Child),
        }
        let (bytes, [endpoint]) = read_packet(&mut self.session, &mut self.data, self.channel)?;
        if bytes != port.to_le_bytes() {
            return Err(Failure::Child);
        }
        Ok(Ok(endpoint))
    }

    // Moves a listener to the program at the other end of `to`, with every claim nobody has read.
    // Answers false when that program is gone, and then the listener stays here.
    pub(super) fn give_listener(&mut self, listener: u64, to: u64) -> Result<bool, Failure> {
        let endpoint = [(listener, Rights::TRANSFER.union(Rights::READ))];
        match send_packet(&mut self.session, &mut self.data, to, &HANDOFF, &endpoint) {
            Err(Failure::Refused(_, status::PEER_CLOSED)) => Ok(false),
            sent => sent.map(|()| true),
        }
    }

    // Waits until the successor has the listener or is gone. What a dying world has in transit dies
    // with it, so the giver may not end before.
    pub(super) fn wait_until_taken(&mut self, to: u64) -> Result<(), Failure> {
        match read_packet(&mut self.session, &mut self.data, to) {
            Ok((HANDOFF, [])) | Err(Failure::Refused(_, status::PEER_CLOSED)) => Ok(()),
            Ok(_) => Err(Failure::Child),
            Err(failure) => Err(failure),
        }
    }

    // Waits for the listener of the program at the other end of `from`.
    pub(super) fn take_listener(&mut self, from: u64) -> Result<u64, Failure> {
        let (HANDOFF, [listener]) = read_packet(&mut self.session, &mut self.data, from)? else {
            return Err(Failure::Child);
        };
        match send_packet(&mut self.session, &mut self.data, from, &HANDOFF, &[]) {
            // The giver may be gone by now. The listener is here either way.
            Ok(()) | Err(Failure::Refused(_, status::PEER_CLOSED)) => Ok(listener),
            Err(failure) => Err(failure),
        }
    }

    // Whether every connection has ended here, with all that was written in the stack.
    pub(super) fn is_vacant(&self) -> bool {
        self.slots.iter().all(|slot| slot.state == State::Free)
    }

    // Takes a connection that waits, if there is one and an area is free for it.
    pub(super) fn accept(&mut self, listener: u64) -> Result<Option<Area>, Failure> {
        loop {
            let mut areas = Area::ALL.into_iter();
            let Some(area) = areas.find(|area| self.slots[area.index()].state == State::Free)
            else {
                return Ok(None);
            };
            let waiting =
                poll_packet::<CLAIM_BYTES, 0>(&mut self.session, &mut self.data, listener)?;
            let Some((claim, [])) = waiting else {
                return Ok(None);
            };
            let claim = Claim::decode(&claim).map_err(malformed)?;
            match self.ask(Request::Adopt { area, claim })? {
                Event::Adopted(Ok(())) => {
                    let slot = &mut self.slots[area.index()];
                    slot.state = State::Open;
                    slot.empty = false;
                    slot.full = false;
                    return Ok(Some(area));
                }
                // The connection has waited too long.
                Event::Adopted(Err(_)) => {}
                _ => return Err(Failure::Child),
            }
        }
    }

    pub(super) fn read(
        &mut self,
        area: Area,
        into: &mut [u8; TEXT_BYTES],
    ) -> Result<Read, Failure> {
        let slot = &mut self.slots[area.index()];
        let message = slot.inbound.pop(into).map_err(broken)?;
        slot.empty = message.is_none();
        let Some(message) = message else {
            return Ok(Read::Nothing);
        };
        let text = Text::decode(message.kind, message.length).map_err(malformed)?;
        Ok(match text {
            Text::Bytes => Read::Bytes(message.length),
            Text::Finish => Read::Finished,
            Text::Broken => Read::Broken,
        })
    }

    // Whether the next `write` or `shutdown` finds a place.
    pub(super) fn has_room(&mut self, area: Area) -> Result<bool, Failure> {
        let slot = &mut self.slots[area.index()];
        slot.full = !slot.outbound.has_room().map_err(broken)?;
        Ok(!slot.full)
    }

    pub(super) fn write(&mut self, area: Area, bytes: &[u8]) -> Result<(), Failure> {
        self.push(area, Text::Bytes, bytes)
    }

    // Ends what this program sends. It goes on reading.
    pub(super) fn shutdown(&mut self, area: Area) -> Result<(), Failure> {
        self.push(area, Text::Finish, &[])
    }

    fn push(&mut self, area: Area, text: Text, bytes: &[u8]) -> Result<(), Failure> {
        let slot = &mut self.slots[area.index()];
        let sent = slot.outbound.push(text.encode(), bytes).map_err(broken)?;
        sent.then_some(()).ok_or(Failure::Child)
    }

    // What was written still goes out. Bytes that nobody has read yet reset the connection.
    pub(super) fn close(&mut self, area: Area) -> Result<(), Failure> {
        self.slots[area.index()].state = State::Closing;
        self.request(Request::Close { area })
    }

    fn request(&mut self, request: Request) -> Result<(), Failure> {
        let (kind, bytes) = request.encode();
        let sent = self.requests.push(kind, &bytes).map_err(broken)?;
        sent.then_some(()).ok_or(Failure::Child)
    }

    fn ask(&mut self, request: Request) -> Result<Event, Failure> {
        self.request(request)?;
        // Its own count, since `wait` must still see a raise that also told of a connection.
        let mut seen = self.seen;
        loop {
            if let Some(answer) = self.take_event()? {
                return Ok(answer);
            }
            self.flush()?;
            if self.events.prepare_sleep().map_err(broken)? {
                seen = sleep(seen)?;
            }
            self.events.end_sleep();
        }
    }

    // The next event but `Closed`, which frees its area here.
    fn take_event(&mut self) -> Result<Option<Event>, Failure> {
        let mut bytes = [0; MESSAGE_BYTES];
        while let Some(message) = self.events.pop(&mut bytes).map_err(broken)? {
            let event = Event::decode(message.kind, &bytes[..message.length]).map_err(malformed)?;
            let Event::Closed { area } = event else {
                return Ok(Some(event));
            };
            let slot = &mut self.slots[area.index()];
            let mut unread = [0; TEXT_BYTES];
            while slot.inbound.pop(&mut unread).map_err(broken)?.is_some() {}
            slot.state = State::Free;
        }
        Ok(None)
    }

    // Shows the stack everything done since the last call, with at most one raise. Requests go
    // last, so that a close never overtakes the bytes before it.
    fn flush(&mut self) -> Result<(), Failure> {
        let mut asleep = self.events.release();
        for slot in &mut self.slots {
            asleep |= slot.outbound.publish();
            asleep |= slot.inbound.release();
        }
        asleep |= self.requests.publish();
        if asleep {
            network_link::raise(self.stack)?;
        }
        Ok(())
    }

    // Sleeps until the stack has an event, bytes or room that a call here has asked for in vain,
    // or a connection to accept.
    pub(super) fn wait(&mut self) -> Result<(), Failure> {
        self.flush()?;
        let mut idle = self.events.prepare_sleep().map_err(broken)?;
        for slot in &mut self.slots {
            if slot.state != State::Open {
                continue;
            }
            if slot.empty {
                idle &= slot.inbound.prepare_sleep().map_err(broken)?;
            }
            if slot.full {
                idle &= slot.outbound.prepare_sleep().map_err(broken)?;
            }
        }
        if idle {
            self.seen = sleep(self.seen)?;
        }
        self.events.end_sleep();
        for slot in &mut self.slots {
            slot.inbound.end_sleep();
            slot.outbound.end_sleep();
        }
        // Nothing has been asked, so an answer here is one too many.
        match self.take_event()? {
            None => Ok(()),
            Some(_) => Err(Failure::Child),
        }
    }
}

// Answers the count once it is not `seen`.
fn sleep(seen: u64) -> Result<u64, Failure> {
    let count = crate::event::wait(seen, u64::MAX);
    (count.cast_signed() > 0)
        .then_some(count)
        .ok_or(Failure::Child)
}
