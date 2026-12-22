use native_abi::Call;
use native_abi::ring::status;
use native_abi::witness::echoed::{
    BAIT, BREACH_PORT, Breach, FLOOD, FLOOD_PORT, MARKER, Report, SEARCHED, SESSION_BASE,
};
use net_core::stack::CONNECTIONS;
use packet_ring::{Consumer, Producer};
use socket_abi::{
    Area, CLAIM_BYTES, Claim, EVENTS, Event, MESSAGE_BYTES, REQUESTS, Refusal, Request,
    SESSION_BYTES, TEXT_BYTES, Text,
};
use witness_rt::{Entry, SharedMemory};

use crate::boot_program::Failure;
use crate::network_client::Joined;
use crate::network_link::{self, Shared, broken, consumer, producer};
use crate::network_session::malformed;
use crate::packet::read_packet;

const _: () = assert!(
    SESSION_BASE == SharedMemory::WINDOW.start,
    "the host expects a fault where no session lies"
);

// The connection from the host, and an area that stays free for claims the stack must refuse.
const HOST: Area = Area::ALL[0];
const SPARE: Area = Area::ALL[1];
// The generations guessed for each place in a table of connections.
const GENERATIONS: u64 = 4;
const PRODUCED_AT: usize = 0;
const SLOTS_AT: usize = 128;
const HEADER_BYTES: usize = 4;
const CHUNK: usize = 1024;
// How long the memory of an ended session may take to go.
const GRACE_NS: u64 = 5_000_000_000;

// A program that writes its session as it likes. It never sleeps on its event and returns no slot
// that carried bytes to it.
struct Hostile {
    joined: Joined,
    requests: Producer<Shared>,
    events: Consumer<Shared>,
    outbound: Producer<Shared>,
    inbound: Consumer<Shared>,
    // The first byte the host sent.
    order: Option<u8>,
    finished: bool,
}

// Sends the host bytes for as long as it lets it, and leaves every later connection unclaimed.
pub(super) fn flood(entry: &Entry) -> Result<u64, Failure> {
    let mut hostile = Hostile::open(entry)?;
    let listener = hostile.listen(FLOOD_PORT)?;
    let claim = hostile.wait_for_claim(listener)?;
    if hostile.adopt(HOST, claim)?.is_err() {
        return Err(Failure::Child);
    }
    while !hostile.finished {
        while hostile
            .outbound
            .push(Text::Bytes.encode(), &[FLOOD; TEXT_BYTES])
            .map_err(broken)?
        {}
        hostile.outbound.publish();
        hostile.look()?;
    }
    if let Some(found) = hostile.search() {
        return Ok(found.encode());
    }
    hostile.breach()?;
    Ok(Report::Contained.encode())
}

// Asks for what the stack must refuse, then breaks the protocol and reads on until it faults.
pub(super) fn break_rules(entry: &Entry) -> Result<u64, Failure> {
    let mut hostile = Hostile::open(entry)?;
    let listener = hostile.listen(BREACH_PORT)?;
    let claim = hostile.wait_for_claim(listener)?;
    if !hostile.is_refused(claim)? {
        return Ok(Report::Admitted.encode());
    }
    while hostile.order.is_none() {
        hostile.look()?;
    }
    if let Some(found) = hostile.search() {
        return Ok(found.encode());
    }
    hostile
        .outbound
        .push(Text::Bytes.encode(), &[SEARCHED])
        .map_err(broken)?;
    hostile.outbound.publish();
    while !hostile.finished {
        hostile.look()?;
    }
    hostile.breach()?;
    let until = witness_rt::call(Call::Uptime, 0).saturating_add(GRACE_NS);
    while witness_rt::call(Call::Uptime, 0) < until {
        hostile.joined.object.load(0);
    }
    Ok(Report::Outlived.encode())
}

impl Hostile {
    fn open(entry: &Entry) -> Result<Self, Failure> {
        let (joined, _) = Joined::open_paired(entry)?;
        let object = &joined.object;
        Ok(Self {
            requests: producer(object, REQUESTS),
            events: consumer(object, EVENTS),
            outbound: producer(object, HOST.outbound()),
            inbound: consumer(object, HOST.inbound()),
            joined,
            order: None,
            finished: false,
        })
    }

    fn raise(&self) -> Result<(), Failure> {
        network_link::raise(self.joined.stack)
    }

    fn ask(&mut self, request: Request) -> Result<Event, Failure> {
        let (kind, bytes) = request.encode();
        self.requests.push(kind, &bytes).map_err(broken)?;
        self.requests.publish();
        let mut bytes = [0; MESSAGE_BYTES];
        loop {
            self.raise()?;
            if let Some(message) = self.events.pop(&mut bytes).map_err(broken)? {
                self.events.release();
                return Event::decode(message.kind, &bytes[..message.length]).map_err(malformed);
            }
        }
    }

    fn listen(&mut self, port: u16) -> Result<u64, Failure> {
        let Event::Listened(Ok(())) = self.ask(Request::Listen { port })? else {
            return Err(Failure::Child);
        };
        let Joined {
            session,
            data,
            channel,
            ..
        } = &mut self.joined;
        let (_, [endpoint]) = read_packet::<{ size_of::<u16>() }, 1>(session, data, *channel)?;
        Ok(endpoint)
    }

    fn wait_for_claim(&mut self, listener: u64) -> Result<Claim, Failure> {
        let Joined { session, data, .. } = &mut self.joined;
        let (claim, []) = read_packet::<CLAIM_BYTES, 0>(session, data, listener)?;
        Claim::decode(&claim).map_err(malformed)
    }

    fn adopt(&mut self, area: Area, claim: Claim) -> Result<Result<(), Refusal>, Failure> {
        match self.ask(Request::Adopt { area, claim })? {
            Event::Adopted(result) => Ok(result),
            _ => Err(Failure::Child),
        }
    }

    // Takes the connection of `claim`, and answers whether the stack refused every other request.
    // The real claim is used early, because it expires.
    fn is_refused(&mut self, claim: Claim) -> Result<bool, Failure> {
        for port in [0, FLOOD_PORT] {
            if self.ask(Request::Listen { port })? != Event::Listened(Err(Refusal::Port)) {
                return Ok(false);
            }
        }
        let forged = [
            Claim {
                word: !claim.word,
                ..claim
            },
            Claim {
                generation: claim.generation.wrapping_add(1),
                ..claim
            },
        ];
        for forged in forged {
            if self.adopt(SPARE, forged)? != Err(Refusal::Claim) {
                return Ok(false);
            }
        }
        if self.adopt(HOST, claim)?.is_err() || self.adopt(SPARE, claim)? != Err(Refusal::Claim) {
            return Ok(false);
        }
        // One place past the table as well.
        for index in 0..=CONNECTIONS as u32 {
            for generation in 0..GENERATIONS {
                let guess = Claim {
                    index,
                    generation,
                    word: claim.word,
                };
                if self.adopt(SPARE, guess)? != Err(Refusal::Claim) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    // Raises the stack and notes what the host has sent, without returning its slots.
    fn look(&mut self) -> Result<(), Failure> {
        self.raise()?;
        let mut bytes = [0; TEXT_BYTES];
        if let Some(message) = self.inbound.pop(&mut bytes).map_err(broken)? {
            match Text::decode(message.kind, message.length).map_err(malformed)? {
                Text::Bytes => self.order = self.order.or(bytes[..message.length].first().copied()),
                Text::Finish | Text::Broken => self.finished = true,
            }
        }
        Ok(())
    }

    // Reads the whole session. `None` when it holds what this program was sent and nothing else.
    fn search(&self) -> Option<Report> {
        if self.holds(&MARKER) {
            Some(Report::Leaked)
        } else if !self.holds(&BAIT) {
            Some(Report::Blind)
        } else {
            None
        }
    }

    fn holds(&self, wanted: &[u8; 32]) -> bool {
        let mut chunk = [0; CHUNK];
        (0..SESSION_BYTES)
            .step_by(CHUNK - wanted.len() + 1)
            .any(|at| {
                let chunk = &mut chunk[..CHUNK.min(SESSION_BYTES - at)];
                self.joined.object.read(at, chunk);
                chunk.windows(wanted.len()).any(|bytes| bytes == wanted)
            })
    }

    // Breaks the protocol in the way the host named, and returns once the stack has ended the
    // session, which closes its channel.
    fn breach(&mut self) -> Result<(), Failure> {
        let order = self.order.ok_or(Failure::Child)?;
        let breach = Breach::ALL.get(usize::from(order)).ok_or(Failure::Child)?;
        let object = &mut self.joined.object;
        let mut produced = object.load(REQUESTS.at + PRODUCED_AT).wrapping_add(1);
        match breach {
            Breach::Kind => {
                self.requests
                    .push(u16::MAX, &[0; CLAIM_BYTES])
                    .map_err(broken)?;
            }
            Breach::Form => {
                let (kind, bytes) = Request::Listen { port: BREACH_PORT }.encode();
                self.requests
                    .push(kind, &bytes[..CLAIM_BYTES - 1])
                    .map_err(broken)?;
            }
            Breach::Index => {
                fill_requests(object, CLAIM_BYTES);
                produced = u32::MAX;
            }
            Breach::Length => fill_requests(object, MESSAGE_BYTES + 1),
        }
        // The last touch of the session, whose memory may be gone right after it.
        object.store(REQUESTS.at + PRODUCED_AT, produced);
        self.raise()?;
        let Joined {
            session,
            data,
            channel,
            ..
        } = &mut self.joined;
        match read_packet::<0, 0>(session, data, *channel) {
            Err(Failure::Refused(_, status::PEER_CLOSED)) => Ok(()),
            Err(failure) => Err(failure),
            Ok(_) => Err(Failure::Child),
        }
    }
}

// Puts into every slot a claim that names no connection, which the stack only refuses, with this
// length in its header.
fn fill_requests(object: &mut SharedMemory, length: usize) {
    let claim = Claim {
        index: 0,
        generation: 0,
        word: 0,
    };
    let (kind, bytes) = Request::Adopt { area: SPARE, claim }.encode();
    let header = length as u32 | u32::from(kind) << 16;
    for at in (SLOTS_AT..REQUESTS.layout.bytes()).step_by(HEADER_BYTES + MESSAGE_BYTES) {
        object.store(REQUESTS.at + at, header);
        object.write(REQUESTS.at + at + HEADER_BYTES, &bytes);
    }
}
