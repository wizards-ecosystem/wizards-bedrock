use native_abi::ring::{Opcode, status};
use native_abi::witness::takeover::Report;
use net_core::stack::{FRAME_BYTES, Frame};
use takeover::wire::{Message, Secret};
use takeover::{Acknowledgement, Role};

use crate::boot_program::{BootProgram, Failure};
use crate::durable_link::{put_frame, take_frame};
use crate::takeover_history;
use crate::takeover_link::Broken;
use crate::takeover_machine::{Machine, PRIMARY_NS, Peer, SIGN_NS, first_bits};
use crate::takeover_stream::PART_BYTES;
use crate::takeover_world::{Checkpoint, Digest, World};

// So much of the kept log after its base makes the next checkpoint worth its time.
const LONG: u64 = 1 << 20;
// Ten times what a world logs of the 17 messages its channel can hold, with 32 KiB sent after each.
pub(super) const RESERVE: u64 = 1 << 20;
const _: () = assert!(
    LONG + 2 * RESERVE <= takeover_history::BYTES as u64,
    "a checkpoint is asked for too late"
);
// A joiner that lacks no more than this has caught up.
const NEAR: u64 = 64 << 10;

// Where the live world is on its way to a checkpoint.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Stage {
    Running,
    // It is to be asked, and gets no more frames.
    Asking,
    Asked,
    Frozen,
}

// A checkpoint later than the base.
pub(super) struct Next {
    pub(super) checkpoint: Checkpoint,
    pub(super) is_offered: bool,
    // The standby has it, with the same digest.
    pub(super) is_confirmed: bool,
    // The world has sent something since, so it was not its last.
    pub(super) is_passed: bool,
}

impl Next {
    pub(super) const fn over(checkpoint: Checkpoint) -> Self {
        Self {
            checkpoint,
            is_offered: false,
            is_confirmed: false,
            is_passed: false,
        }
    }
}

impl Machine {
    // The first holder makes the world.
    pub(super) fn found(&mut self, now: u64) -> Result<(), Failure> {
        let base = Checkpoint::first(&mut self.program)?;
        self.tell(Report::Digest(first_bits(&base.digest)))?;
        self.history.reset(base.position);
        self.world = Some(World::record(&mut self.program, &self.log, &base)?);
        self.base = Some(base);
        self.announce_at = now;
        Ok(())
    }

    // A frame of the live world, or its word that it goes to a checkpoint.
    pub(super) fn take_from_world(
        &mut self,
        now: u64,
        frame: &Frame,
        length: usize,
    ) -> Result<(), Failure> {
        if let Some(next) = &mut self.next {
            next.is_passed = true;
        }
        if length == 0 {
            if self.stage != Stage::Frozen
                && let Some(world) = &self.world
            {
                world.freeze(&mut self.program)?;
                self.stage = Stage::Frozen;
                self.probes = false;
            }
            return Ok(());
        }
        // Read after the frame was taken, so it is past every record the frame depends on.
        if let Some(position) = self.copy_log()? {
            self.withhold(now, frame, length, position);
        }
        Ok(())
    }

    fn copy_log(&mut self) -> Result<Option<u64>, Failure> {
        match &mut self.world {
            Some(world) => world
                .copy(&mut self.program, &self.log, &mut self.history)
                .map(Some),
            None => Ok(None),
        }
    }

    pub(super) fn serve_world(&mut self, now: u64) -> Result<(), Failure> {
        self.copy_log()?;
        self.announce(now)?;
        if self.is_finished() {
            return self.finish();
        }
        let Some(world) = &self.world else {
            return Ok(());
        };
        let channel = world.channel;
        if self.probes && world.try_freeze(&mut self.program)? {
            self.stage = Stage::Frozen;
            self.probes = false;
            self.empty_channel(now)?;
        }
        self.settle()?;
        if self.is_held_up_by_joiner() {
            self.leave_peer();
            self.settle()?;
        }
        if self.next.is_none() {
            if self.stage == Stage::Frozen {
                self.checkpoint()?;
            } else if self.stage == Stage::Running
                && let Some(base) = &self.base
                && self.history.end - base.position >= LONG
            {
                self.stage = Stage::Asking;
            }
        }
        if self.stage == Stage::Asking
            && let Some(channel) = channel
        {
            let BootProgram { session, data, .. } = &mut self.program;
            match put_frame(session, data, channel, &[]) {
                Ok(true) => self.stage = Stage::Asked,
                // One that has ended goes to no checkpoint.
                Ok(false) | Err(Failure::Refused(_, status::PEER_CLOSED)) => {}
                Err(failure) => return Err(failure),
            }
        }
        Ok(())
    }

    // Read after the world goes on, its word for this checkpoint would pass for that of another.
    fn empty_channel(&mut self, now: u64) -> Result<(), Failure> {
        let mut frame = [0; FRAME_BYTES];
        while let Some(channel) = self.world.as_ref().and_then(|world| world.channel)
            && let Some(length) = take_frame(&mut self.program.data, channel, 0, &mut frame)?
        {
            self.take_from_world(now, &frame, length)?;
        }
        Ok(())
    }

    // What later parts of a pass can make possible for `serve_world`.
    pub(super) fn is_due(&self) -> bool {
        self.member.grant().is_some()
            && self.world.is_some()
            && (self.is_finished() || self.can_settle())
    }

    fn is_finished(&self) -> bool {
        let is_closed = self
            .world
            .as_ref()
            .is_some_and(|world| world.channel.is_none());
        self.ending.is_some() && is_closed && self.withheld.first().is_none()
    }

    // The world and its clients never wait for a machine that only joins.
    fn is_held_up_by_joiner(&self) -> bool {
        matches!(self.member.role(), Role::Alone { .. })
            && self.peer.is_some()
            && self.next.is_some()
            && (self.stage == Stage::Frozen || self.history.room() < 2 * RESERVE)
    }

    // Not the world's last one, so the replay at the end has a part of the log to go through.
    fn can_settle(&self) -> bool {
        self.next.as_ref().is_some_and(|next| {
            (next.is_passed || self.stage == Stage::Frozen)
                && (next.is_confirmed || self.peer.is_none())
        })
    }

    fn settle(&mut self) -> Result<(), Failure> {
        if self.can_settle()
            && let Some(next) = self.next.take()
        {
            self.rebase(next.checkpoint)?;
        }
        Ok(())
    }

    pub(super) fn rebase(&mut self, checkpoint: Checkpoint) -> Result<(), Failure> {
        self.history.drop_before(checkpoint.position);
        if let Some(old) = self.base.replace(checkpoint) {
            self.program.handle(Opcode::Close, old.snapshot)?;
        }
        Ok(())
    }

    fn checkpoint(&mut self) -> Result<(), Failure> {
        // The world is parked, so its log ends where its `Start` will lie.
        let position = self.copy_log()?.ok_or(Failure::Child)?;
        let world = self.world.as_mut().ok_or(Failure::Child)?;
        let snapshot = world.capture(&mut self.program)?;
        world.resume(&mut self.program)?;
        self.stage = Stage::Running;
        let checkpoint = Checkpoint::of(&mut self.program, snapshot, position)?;
        self.next = Some(Next::over(checkpoint));
        self.tell(Report::Digest(first_bits(&checkpoint.digest)))
    }

    // The base and the kept log must give the world's last checkpoint again.
    fn finish(&mut self) -> Result<(), Failure> {
        let Some(over) = self.ending.take() else {
            return Ok(());
        };
        if let Some(world) = self.world.take() {
            world.end(&mut self.program)?;
        }
        self.is_over = true;
        self.stage = Stage::Running;
        self.probes = false;
        if over.check != 0 {
            return self.tell(Report::Strayed(over.check));
        }
        match self.replay_again()? {
            Ok(digest) => self.tell(Report::Replayed(first_bits(&digest))),
            Err(check) => self.tell(Report::Strayed(check)),
        }
    }

    // The digest at the last checkpoint of a world that has ended, or the check its replay failed.
    pub(super) fn replay_again(&mut self) -> Result<Result<Digest, u64>, Failure> {
        let base = self.base.as_ref().ok_or(Failure::Child)?;
        let first = base.digest;
        let mut world = World::replay(&mut self.program, &mut self.log, &self.history, base)?;
        let (last, over) = world.catch_up(&mut self.program, &mut self.log, &self.history)?;
        let over = match over {
            Some(over) => over,
            None => world.finish(&mut self.program)?,
        };
        world.end(&mut self.program)?;
        if over.check != 0 {
            return Ok(Err(over.check));
        }
        // A standby's base can be the last checkpoint itself.
        Ok(Ok(last.map_or(first, |(_, digest)| digest)))
    }

    pub(super) fn serve_peer(&mut self, now: u64) -> Result<(), Failure> {
        while let Some(joiner) = self.host.joiner()? {
            let is_vacant = self.peer.is_none() || now >= self.heard_at + PRIMARY_NS;
            if matches!(self.member.role(), Role::Alone { .. }) && is_vacant {
                self.leave_peer();
                self.link.open(joiner, &mut self.host);
                self.peer = Some(Peer::default());
                self.heard_at = now;
                self.sign_at = now;
                self.announce_at = now;
            } else {
                self.host.abort(joiner);
            }
        }
        if !self.hear_standby(now)? {
            self.leave_peer();
        }
        self.pair_when_near()?;
        self.offer()?;
        if self.speak_to_standby(now).is_err() {
            self.leave_peer();
        }
        Ok(())
    }

    // Answers false when the link must end.
    fn hear_standby(&mut self, now: u64) -> Result<bool, Failure> {
        while let Some(peer) = &mut self.peer {
            let is_known = match self.link.next(&mut self.host) {
                Ok(None) => return Ok(true),
                Ok(Some(Message::Hello(identity))) if peer.identity.is_none() => {
                    peer.identity = Some(identity);
                    true
                }
                Ok(Some(Message::Acknowledgement(message))) => self.acknowledged(message),
                Ok(Some(Message::Digest {
                    term,
                    position,
                    digest,
                })) => self.compare(now, term, position, digest)?,
                Err(Broken) | Ok(Some(_)) => false,
            };
            if !is_known {
                return Ok(false);
            }
            self.heard_at = now;
        }
        Ok(true)
    }

    fn acknowledged(&mut self, message: Acknowledgement) -> bool {
        let Some(peer) = &mut self.peer else {
            return false;
        };
        if peer.identity != Some(message.standby)
            || self.member.grant().map(|grant| grant.term) != Some(message.term)
            || message.held > self.history.end
        {
            return false;
        }
        peer.held = peer.held.max(message.held);
        // Before there is a pair its word counts only for `pair_when_near`.
        matches!(self.member.role(), Role::Alone { .. }) || self.member.acknowledged(message)
    }

    fn compare(
        &mut self,
        now: u64,
        term: u64,
        position: u64,
        digest: Digest,
    ) -> Result<bool, Failure> {
        let (Some(peer), Some(base)) = (&mut self.peer, &self.base) else {
            return Ok(false);
        };
        if self.member.grant().map(|grant| grant.term) != Some(term) {
            return Ok(false);
        }
        let (mine, is_had) = match &mut self.next {
            Some(next) if next.checkpoint.position == position && peer.has_base => {
                (next.checkpoint.digest, &mut next.is_confirmed)
            }
            _ if base.position == position => (base.digest, &mut peer.has_base),
            _ => return Ok(false),
        };
        if mine != digest {
            self.tell(Report::DigestDiffers)?;
            // The clients saw this machine's world, so it goes on without the other copy.
            self.claim(now);
            return Ok(false);
        }
        *is_had = true;
        Ok(true)
    }

    fn pair_when_near(&mut self) -> Result<(), Failure> {
        let Role::Alone { term, .. } = self.member.role() else {
            return Ok(());
        };
        if let Some(peer) = &mut self.peer
            && peer.has_base
            && self.history.end.saturating_sub(peer.held) <= NEAR
            && let Some(standby) = peer.identity
            && self.member.pair(standby)
        {
            peer.owes_pairing = true;
            self.tell(Report::Paired(term))?;
        }
        Ok(())
    }

    // Starts the next snapshot on its way: the base first, and then each later one over it.
    fn offer(&mut self) -> Result<(), Failure> {
        let (Some(peer), Some(base)) = (&mut self.peer, &self.base) else {
            return Ok(());
        };
        if peer.identity.is_none() || !self.stream.is_vacant() {
            return Ok(());
        }
        if !peer.is_offered {
            peer.is_offered = true;
            let whole = (base.snapshot, base.position);
            self.stream.export(&mut self.program, whole, 0)?;
        } else if peer.has_base
            && let Some(next) = &mut self.next
            && !next.is_offered
        {
            next.is_offered = true;
            let later = (next.checkpoint.snapshot, next.checkpoint.position);
            self.stream
                .export(&mut self.program, later, base.snapshot)?;
        }
        Ok(())
    }

    fn speak_to_standby(&mut self, now: u64) -> Result<(), Broken> {
        let (Some(grant), Some(peer)) = (self.member.grant(), &mut self.peer) else {
            return Ok(());
        };
        let mut part = [0; PART_BYTES];
        let mut chunk = [0; PART_BYTES];
        while self.link.is_free(now, &mut self.host)? && peer.identity.is_some() {
            let message = if peer.owes_pairing {
                peer.owes_pairing = false;
                Message::Pairing(self.member.pairing().ok_or(Broken)?)
            } else if now >= self.sign_at {
                Message::Alive(grant)
            } else if let Some(sent) = &mut peer.sent
                && *sent < self.history.end
            {
                let position = *sent;
                let count = self.history.read(position, &mut chunk);
                *sent += count as u64;
                Message::Log {
                    term: grant.term,
                    position,
                    bytes: Secret(&chunk[..count]),
                }
            } else if self.link.is_drained(&self.host)
                && let Some(next) = self.stream.next(grant.term, &mut part)
            {
                peer.sent.get_or_insert(next.position);
                // The standby's stack has acknowledged the part before.
                self.heard_at = now;
                Message::Snapshot(next)
            } else {
                break;
            };
            self.link.send(now, &mut self.host, message)?;
            self.sign_at = now + SIGN_NS;
        }
        // What is on its way already is a sign, and a peer that has not said who it is gets none.
        if now >= self.sign_at {
            self.sign_at = now + SIGN_NS;
        }
        Ok(())
    }
}
