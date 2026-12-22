use core::convert::Infallible;

use native_abi::Call;
use native_abi::ring::{Opcode, status};
use native_abi::witness::takeover::{Report, Standby};
use net_core::stack::{FRAME_BYTES, Frame};
use takeover::{Grant, Identity, Member, Role};
use witness_rt::{Entry, Ring};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES};
use crate::durable_link::{draw, place, put_frame};
use crate::network_link::MESSAGE_BYTES;
use crate::replaying::Log;
use crate::takeover_card::{Card, Receiver};
use crate::takeover_history::{self, History};
use crate::takeover_host::{ADDRESS_BYTES, Host, SERVICE, address, announcement};
use crate::takeover_link::Link;
use crate::takeover_primary::{Next, RESERVE, Stage};
use crate::takeover_standby::Copying;
use crate::takeover_stream::Stream;
use crate::takeover_wait::{Awaited, wait};
use crate::takeover_withheld::{Entry as Held, Withheld};
use crate::takeover_world::{Checkpoint, Digest, Over, World, open_log};

const KEPT_AT: u64 = 0x5800_0000;
const FRAMES_AT: u64 = 0x5900_0000;
const LEAVING_AT: u64 = 0x5910_0000;
const COMING_AT: u64 = 0x5920_0000;
const _: () = assert!(
    KEPT_AT + takeover_history::BYTES as u64 <= FRAMES_AT,
    "the frames lie over the kept log"
);

const MILLISECOND: u64 = 1_000_000;
const ASK_NS: u64 = 100 * MILLISECOND;
// How long nothing else must have been said before a sign of life is.
pub(super) const SIGN_NS: u64 = 200 * MILLISECOND;
// Shorter than a primary's, so of two that lost only the link the standby asks first.
const STANDBY_NS: u64 = 2_000 * MILLISECOND;
pub(super) const PRIMARY_NS: u64 = 3_000 * MILLISECOND;
// A joiner says nothing while it imports a whole snapshot.
const JOINER_NS: u64 = 30_000 * MILLISECOND;
pub(super) const ANNOUNCE_NS: u64 = 1_000 * MILLISECOND;
const JOIN_NS: u64 = 500 * MILLISECOND;
const RETRY_NS: u64 = MILLISECOND;

// What this machine keeps in mind about the one at the other end of the link.
#[derive(Default)]
pub(super) struct Peer {
    // Of the one that joined this holder, once it has said.
    pub(super) identity: Option<Identity>,
    // Up to where the kept log was sent, or for a standby where the log it is sent begins.
    pub(super) sent: Option<u64>,
    pub(super) held: u64,
    pub(super) is_offered: bool,
    pub(super) has_base: bool,
    pub(super) owes_pairing: bool,
    // Of a holder this machine joined.
    pub(super) owes_hello: bool,
    pub(super) owes_digest: Option<(u64, Digest)>,
    pub(super) acknowledged: u64,
}

pub(super) struct Machine {
    pub(super) program: BootProgram,
    card: Card,
    pub(super) host: Host,
    pub(super) me: Identity,
    pub(super) member: Member,
    newest: Option<Grant>,
    pub(super) log: Log,
    pub(super) stream: Stream,
    pub(super) history: History,
    // Where the kept log begins, and the later checkpoint that will take its place.
    pub(super) base: Option<Checkpoint>,
    pub(super) next: Option<Next>,
    pub(super) world: Option<World>,
    // How the world's log ended, until this machine has dealt with it, and whether it did.
    pub(super) ending: Option<Over>,
    pub(super) is_over: bool,
    pub(super) stage: Stage,
    // The world can be parked without having said so to this machine.
    pub(super) probes: bool,
    pub(super) withheld: Withheld,
    pub(super) copying: Copying,
    pub(super) link: Link,
    pub(super) peer: Option<Peer>,
    // A frame for the service that its world had no room for.
    inbound: Option<usize>,
    inbound_frame: Frame,
    pub(super) heard_at: u64,
    pub(super) sign_at: u64,
    ask_at: u64,
    join_at: u64,
    pub(super) announce_at: u64,
    event: u64,
    speaker: Option<u64>,
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    match serve(entry) {
        Ok(never) => match never {},
        Err(failure) => Ok(Report::Broken(failure.exit_status()).encode()),
    }
}

fn serve(entry: &Entry) -> Result<Infallible, Failure> {
    let mut program = BootProgram::open(entry)?;
    let mut ring = Ring::mapped(entry.ring());
    let kept = ring.place_zeroed(KEPT_AT).ok_or(Failure::Child)?;
    let frames = ring.place_zeroed(FRAMES_AT).ok_or(Failure::Child)?;
    let leaving = ring.place_zeroed(LEAVING_AT).ok_or(Failure::Child)?;
    let coming = ring.place_zeroed(COMING_AT).ok_or(Failure::Child)?;
    let (session, stack, storage) = place(entry)?;
    program.session = session;
    let mut identity = [0; 16];
    // Its first byte is part of an address, where these two are the service's and the broadcast's.
    while matches!(identity[0], 0 | u8::MAX) {
        draw(&mut program.session, &program.data, &mut identity)?;
    }
    let me = Identity(identity);
    let card = Card::start(&mut program, [SERVICE, address(me)])?;
    let host = Host::start(&mut program, stack, storage, me)?;
    let mut machine = Machine {
        log: open_log(&mut program)?,
        stream: Stream::open(&mut program)?,
        program,
        card,
        host,
        me,
        member: Member::new(me),
        newest: None,
        history: History::over(kept),
        base: None,
        next: None,
        world: None,
        ending: None,
        is_over: false,
        stage: Stage::Running,
        probes: false,
        withheld: Withheld::over(frames),
        copying: Copying::new(Standby::Keeps),
        link: Link::over(leaving, coming),
        peer: None,
        inbound: None,
        inbound_frame: [0; FRAME_BYTES],
        heard_at: 0,
        sign_at: 0,
        ask_at: 0,
        join_at: 0,
        announce_at: 0,
        event: 0,
        speaker: None,
    };
    loop {
        let now = witness_rt::call(Call::Uptime, 0);
        machine.take_arrivals(now)?;
        machine.hear_arbiter(now)?;
        if machine.member.grant().is_some() {
            machine.serve_world(now)?;
            machine.serve_peer(now)?;
        } else {
            machine.meet_holder(now)?;
        }
        // Only now, since a word of the peer's can have waited while this machine was held up.
        machine.suspect(now)?;
        machine.ask_arbiter(now)?;
        machine.send(now)?;
        machine.sleep()?;
    }
}

impl Machine {
    // One program ends before the next starts, so the host reads their statuses in order.
    pub(super) fn tell(&mut self, report: Report) -> Result<(), Failure> {
        if let Some(last) = self.speaker.take() {
            self.program.wait(last)?;
        }
        let child = Child {
            world: 0,
            argument: report.encode(),
            stack_pages: STACK_PAGES,
            grants: None,
        };
        let (process, channel) = self.program.spawn_with_initializer(child, true, &[])?;
        self.program.handle(Opcode::Close, channel)?;
        self.speaker = Some(process);
        Ok(())
    }

    // Any word of the arbiter's, or of a primary about its own grant.
    pub(super) fn learn(&mut self, now: u64, grant: Grant) -> Result<(), Failure> {
        if self.newest.is_none_or(|newest| newest.term < grant.term) {
            self.newest = Some(grant);
        }
        let before = self.member.role();
        self.member.learn(grant);
        match (before, self.member.role()) {
            (Role::Founding, Role::Alone { term, .. }) => {
                self.tell(Report::Granted(term))?;
                self.found(now)
            }
            (Role::Following { .. }, Role::Alone { term, released }) => {
                self.take_over(now, term, released)
            }
            (Role::Paired { .. }, Role::Alone { term, .. }) => {
                self.leave_peer();
                self.tell(Report::Granted(term))
            }
            (Role::Idle { .. }, _) => Ok(()),
            (_, Role::Idle { least }) => {
                self.give_up()?;
                self.tell(Report::Refused(least))
            }
            _ => Ok(()),
        }
    }

    fn hear_arbiter(&mut self, now: u64) -> Result<(), Failure> {
        while let Some(grant) = self.host.granted()? {
            self.learn(now, grant)?;
        }
        Ok(())
    }

    fn ask_arbiter(&mut self, now: u64) -> Result<(), Failure> {
        if self.asks() && now >= self.ask_at {
            self.host.ask(self.member.ask())?;
            self.ask_at = now + ASK_NS;
        }
        Ok(())
    }

    fn asks(&self) -> bool {
        self.claims() || matches!(self.member.role(), Role::Idle { .. })
    }

    pub(super) const fn claims(&self) -> bool {
        self.member.ask().term != 0
    }

    // Asks for the next term without a wait.
    pub(super) fn claim(&mut self, now: u64) -> bool {
        let claims = self.member.claim();
        if claims {
            self.ask_at = now;
        }
        claims
    }

    // Until when this machine goes on without a word from the other one.
    fn patience(&self) -> Option<u64> {
        match self.member.role() {
            Role::Paired {
                claims: false,
                pair,
                ..
            } => {
                let first = self.withheld.first().map(|(_, held)| held);
                let waiting = first.filter(|held| held.position > pair.held);
                let since = waiting.map_or(u64::MAX, |held| held.since);
                Some(since.min(self.heard_at) + PRIMARY_NS)
            }
            Role::Alone { .. } if self.peer.is_some() => Some(self.heard_at + JOINER_NS),
            Role::Following { claims: false, .. } | Role::Joining { .. } => {
                Some(self.heard_at + STANDBY_NS)
            }
            _ => None,
        }
    }

    fn suspect(&mut self, now: u64) -> Result<(), Failure> {
        if self.patience().is_none_or(|until| now < until) {
            return Ok(());
        }
        if self.claim(now) {
            return Ok(());
        }
        if matches!(self.member.role(), Role::Joining { .. }) {
            self.renew(now)?;
        } else {
            self.leave_peer();
        }
        Ok(())
    }

    pub(super) fn leave_peer(&mut self) {
        self.link.close(&mut self.host);
        self.peer = None;
        self.stream.clear();
        if let Some(next) = &mut self.next {
            next.is_offered = false;
            next.is_confirmed = false;
        }
    }

    // Forgets the world, which another machine answers for, and all that was copied of it.
    pub(super) fn give_up(&mut self) -> Result<(), Failure> {
        self.leave_peer();
        if let Some(world) = self.world.take() {
            world.end(&mut self.program)?;
        }
        let next = self.next.take().map(|next| next.checkpoint);
        for checkpoint in self.base.take().into_iter().chain(next) {
            self.program.handle(Opcode::Close, checkpoint.snapshot)?;
        }
        self.withheld.clear();
        self.inbound = None;
        self.ending = None;
        self.is_over = false;
        self.stage = Stage::Running;
        self.probes = false;
        Ok(())
    }

    // As after a restart, but at the address the driver knows.
    pub(super) fn renew(&mut self, now: u64) -> Result<(), Failure> {
        self.give_up()?;
        let fresh = &mut self.me.0[ADDRESS_BYTES..];
        draw(&mut self.program.session, &self.program.data, fresh)?;
        self.member = Member::new(self.me);
        self.join_at = now + JOIN_NS;
        self.ask_at = self.join_at;
        Ok(())
    }

    // The holder of the newest term, once it is time to join it.
    pub(super) fn holder_to_join(&self, now: u64) -> Option<Grant> {
        let Role::Idle { least } = self.member.role() else {
            return None;
        };
        self.newest
            .filter(|newest| newest.term >= least && now >= self.join_at)
    }

    fn take_arrivals(&mut self, now: u64) -> Result<(), Failure> {
        let mut frame = [0; MESSAGE_BYTES];
        while let Some(length) = self.card.take(Receiver::Own, &mut frame)? {
            self.host.receive(now, &frame[..length]);
        }
        let channel = self.world.as_ref().and_then(|world| world.channel);
        while self.wants_service_frames() {
            let length = match self.inbound.take() {
                Some(length) => length,
                None => match self.card.take(Receiver::Service, &mut frame)? {
                    Some(length) => {
                        self.inbound_frame[..length].copy_from_slice(&frame[..length]);
                        length
                    }
                    None => break,
                },
            };
            let Some(channel) = channel else { continue };
            let BootProgram { session, data, .. } = &mut self.program;
            match put_frame(session, data, channel, &self.inbound_frame[..length]) {
                // One for a world that has ended is lost.
                Ok(true) | Err(Failure::Refused(_, status::PEER_CLOSED)) => {}
                Ok(false) => {
                    self.inbound = Some(length);
                    break;
                }
                Err(failure) => return Err(failure),
            }
        }
        Ok(())
    }

    // A machine without a live world takes them to drop them.
    fn wants_service_frames(&self) -> bool {
        self.world
            .as_ref()
            .is_none_or(|world| world.channel.is_none())
            || self.stage == Stage::Running && self.history.room() > RESERVE
    }

    // One that claims may have lost its term, and then would take the address from the new holder.
    fn announces(&self) -> bool {
        let is_live = self
            .world
            .as_ref()
            .is_some_and(|world| world.channel.is_some());
        is_live && !self.claims()
    }

    // A late frame of an earlier holder, or a lost announcement, turns a switch the wrong way.
    pub(super) fn announce(&mut self, now: u64) -> Result<(), Failure> {
        if !self.announces() || now < self.announce_at {
            return Ok(());
        }
        self.announce_at = now + ANNOUNCE_NS;
        let mut frame = [0; FRAME_BYTES];
        let length = announcement(&mut frame).ok_or(Failure::Child)?;
        self.withhold(now, &frame, length, self.history.whole);
        Ok(())
    }

    // Every frame from the service's address goes through here, and to the card only from `send`.
    pub(super) fn withhold(&mut self, now: u64, frame: &Frame, length: usize, position: u64) {
        let held = Held {
            length,
            position,
            since: now,
        };
        self.withheld.push(frame, held);
    }

    pub(super) fn send(&mut self, now: u64) -> Result<(), Failure> {
        while self.card.has_room()?
            && let Some((frame, held)) = self.withheld.first()
            && self.member.release(held.position)
        {
            self.card.send(frame, held.length)?;
            self.withheld.drop_first();
        }
        let mut frame = [0; FRAME_BYTES];
        while self.card.has_room()?
            && let Some(length) = self.host.transmit(now, &mut frame)
        {
            self.card.send(&frame, length)?;
        }
        self.card.flush()
    }

    fn next_deadline(&self, now: u64) -> u64 {
        let mut deadline = self.host.next_deadline();
        if self.asks() {
            deadline = deadline.min(self.ask_at);
        }
        if self.join_at > now {
            deadline = deadline.min(self.join_at);
        }
        if let Some(until) = self.patience() {
            deadline = deadline.min(until);
        }
        if self.peer.is_some() {
            deadline = deadline.min(self.sign_at);
        }
        if self.announces() {
            deadline = deadline.min(self.announce_at);
        }
        if self.probes || self.waits_for_channel() {
            deadline = deadline.min(now + RETRY_NS);
        }
        deadline
    }

    // Nothing tells that a full channel has room again.
    fn waits_for_channel(&self) -> bool {
        self.inbound.is_some() && self.wants_service_frames() || self.stage == Stage::Asking
    }

    fn sleep(&mut self) -> Result<(), Failure> {
        let now = witness_rt::call(Call::Uptime, 0);
        let mut deadline = self.next_deadline(now);
        // With no room on the ring to the card, only the driver can end the wait to send.
        let is_full = !self.card.has_room()?;
        if is_full {
            deadline = deadline.max(now + MILLISECOND);
        }
        let for_service = self.inbound.is_none() && self.wants_service_frames();
        let is_idle = self.card.prepare_sleep(for_service, is_full)?;
        let patience = match deadline {
            _ if !is_idle || self.is_due() => Some(0),
            u64::MAX => None,
            deadline => Some(deadline.saturating_sub(now)),
        };
        let world = self.world.as_ref();
        let awaited = Awaited {
            event: self.event,
            channel: world.and_then(|world| world.channel),
            log: world.filter(|_| self.ending.is_none()).map(World::awaited),
        };
        let mut frame = [0; FRAME_BYTES];
        let BootProgram { session, data, .. } = &mut self.program;
        let found = wait(session, data, &awaited, patience, &mut frame)?;
        self.card.end_sleep();
        if let Some(event) = found.event {
            self.event = event;
        }
        if let Some(answer) = found.log {
            match (answer.status, &mut self.world) {
                (status::OK, Some(world)) => world.saw(answer.value),
                (status::DEAD, _) => {
                    self.ending = Some(Over {
                        check: answer.extra,
                    });
                }
                (code, _) => return Err(Failure::Refused(Opcode::LogAdvance, code)),
            }
        }
        if let Some(length) = found.frame {
            let now = witness_rt::call(Call::Uptime, 0);
            self.take_from_world(now, &frame, length)?;
        }
        if found.is_closed
            && let Some(world) = &mut self.world
            && let Some(channel) = world.channel.take()
        {
            self.program.handle(Opcode::Close, channel)?;
        }
        Ok(())
    }

    pub(super) fn draw_kind(&mut self) -> Result<Standby, Failure> {
        let mut byte = [0];
        draw(&mut self.program.session, &self.program.data, &mut byte)?;
        Ok(match byte[0] % 2 {
            0 => Standby::Replays,
            _ => Standby::Keeps,
        })
    }
}

// What a report can hold of a digest.
pub(super) fn first_bits(digest: &Digest) -> u64 {
    let [a, b, c, d, e, f, ..] = *digest;
    u64::from_be_bytes([0, 0, a, b, c, d, e, f])
}
