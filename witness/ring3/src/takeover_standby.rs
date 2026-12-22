use native_abi::ring::Opcode;
use native_abi::witness::takeover::{Report, Standby};
use takeover::wire::{Message, Secret};
use takeover::{Grant, Pairing, Role};

use crate::boot_program::Failure;
use crate::recording::digest_of;
use crate::takeover_link::Broken;
use crate::takeover_machine::{Machine, Peer, SIGN_NS, first_bits};
use crate::takeover_primary::{Next, Stage};
use crate::takeover_world::{Checkpoint, Digest, Reached, World};

// How this machine keeps the holder's world, from its joining to the end of the term.
pub(super) struct Copying {
    kind: Standby,
    is_reported: bool,
    // The last checkpoint of the replay, for when the same one comes as a snapshot.
    replayed: Reached,
}

impl Copying {
    pub(super) const fn new(kind: Standby) -> Self {
        Self {
            kind,
            is_reported: false,
            replayed: None,
        }
    }
}

// What a message was, once its bytes are where they belong.
enum Heard {
    Alive(Grant),
    Pairing(Pairing),
    Stored,
    // The snapshot whose `Start` lies here has come in whole, and must have this digest.
    Snapshot(u64, Digest),
}

impl Machine {
    // A machine that holds no term joins who does, copies its world and waits for its loss.
    pub(super) fn meet_holder(&mut self, now: u64) -> Result<(), Failure> {
        while let Some(joiner) = self.host.joiner()? {
            self.host.abort(joiner);
        }
        if let Some(holder) = self.holder_to_join(now)
            && self.member.join(holder)
        {
            self.copying = Copying::new(self.draw_kind()?);
            let connection = self.host.connect(now, holder.holder)?;
            self.link.open(connection, &mut self.host);
            self.peer = Some(Peer {
                owes_hello: true,
                ..Peer::default()
            });
            self.heard_at = now;
            self.sign_at = now;
        }
        if !self.hear_holder(now)? {
            return self.lose_holder(now);
        }
        // The holder's frames wait for this word, which needs nothing of the replay.
        if let Some((term, _)) = self.standby_term() {
            if self.speak_to_holder(now, term).is_err() {
                return self.lose_holder(now);
            }
            self.send(now)?;
        }
        if !self.keep_up()? {
            return self.discard_copy(now);
        }
        // The last word can have ended this machine's part in the term.
        let Some((term, is_following)) = self.standby_term() else {
            return Ok(());
        };
        if is_following && !self.copying.is_reported {
            self.copying.is_reported = true;
            self.tell(Report::Following(term, self.copying.kind))?;
        }
        if self.speak_to_holder(now, term).is_err() {
            return self.lose_holder(now);
        }
        Ok(())
    }

    fn standby_term(&self) -> Option<(u64, bool)> {
        match self.member.role() {
            Role::Joining { term, .. } => Some((term, false)),
            Role::Following { term, .. } => Some((term, true)),
            _ => None,
        }
    }

    // One that follows keeps its copy and will claim. One that only joined begins again.
    fn lose_holder(&mut self, now: u64) -> Result<(), Failure> {
        self.leave_peer();
        match self.member.role() {
            Role::Joining { .. } => self.renew(now),
            _ => Ok(()),
        }
    }

    // The copy is not the world that the holder runs, so nobody may be served from it.
    fn discard_copy(&mut self, now: u64) -> Result<(), Failure> {
        // The next term can already be this identity's, and then no other machine gets it.
        if self.claims() {
            return Err(Failure::Child);
        }
        self.renew(now)
    }

    // Answers false when the link must end.
    fn hear_holder(&mut self, now: u64) -> Result<bool, Failure> {
        while let Some((term, is_following)) = self.standby_term() {
            let heard = match self.next_heard(term) {
                Err(Broken) => return Ok(false),
                Ok(None) => return Ok(true),
                Ok(Some(heard)) => heard,
            };
            self.heard_at = now;
            let is_right = match heard {
                Heard::Alive(grant) => {
                    self.learn(now, grant)?;
                    true
                }
                Heard::Pairing(pairing) => {
                    // The primary counts only what it is told from here on.
                    if let Some(peer) = &mut self.peer {
                        peer.acknowledged = 0;
                    }
                    !is_following && self.member.follow(pairing)
                }
                Heard::Stored => self.base.is_none() || self.member.hold(term, self.history.whole),
                Heard::Snapshot(position, digest) => self.receive_snapshot(position, digest)?,
            };
            if !is_right {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn next_heard(&mut self, mine: u64) -> Result<Option<Heard>, Broken> {
        let Some(peer) = &mut self.peer else {
            return Ok(None);
        };
        let Some(message) = self.link.next(&mut self.host)? else {
            return Ok(None);
        };
        Ok(Some(match message {
            Message::Alive(grant) => Heard::Alive(grant),
            Message::Pairing(pairing) => Heard::Pairing(pairing),
            Message::Log {
                term,
                position,
                bytes: Secret(bytes),
            } if term == mine && position == self.history.end && peer.sent.is_some() => {
                self.history.append(bytes).map_err(|_| Broken)?;
                Heard::Stored
            }
            Message::Snapshot(part) if part.term == mine && self.next.is_none() => {
                // The first part of the first snapshot says where the log to come begins.
                if peer.sent.is_none() {
                    self.history.reset(part.position);
                    peer.sent = Some(part.position);
                }
                if self.stream.take(&part).ok_or(Broken)? {
                    Heard::Snapshot(part.position, part.digest)
                } else {
                    Heard::Stored
                }
            }
            _ => return Err(Broken),
        }))
    }

    fn receive_snapshot(&mut self, position: u64, digest: Digest) -> Result<bool, Failure> {
        let base = self.base.as_ref().map_or(0, |base| base.snapshot);
        let Some(snapshot) = self.stream.import(&mut self.program, base)? else {
            return Ok(false);
        };
        let checkpoint = Checkpoint::of(&mut self.program, snapshot, position)?;
        // What this machine had stays right, and the holder ends the link once it hears of this.
        if checkpoint.digest != digest {
            self.program.handle(Opcode::Close, snapshot)?;
            if let Some(peer) = &mut self.peer {
                peer.owes_digest = Some((position, checkpoint.digest));
            }
            self.tell(Report::DigestDiffers)?;
            return Ok(true);
        }
        self.next = Some(Next::over(checkpoint));
        self.tell(Report::Digest(first_bits(&checkpoint.digest)))?;
        Ok(true)
    }

    // Compares the two ways this machine came to one checkpoint, once it has gone both.
    fn agree(&mut self) -> Result<bool, Failure> {
        let (Some((position, replayed)), Some(next)) = (self.copying.replayed, &self.next) else {
            return Ok(true);
        };
        if next.checkpoint.position != position || next.checkpoint.digest == replayed {
            return Ok(true);
        }
        self.tell(Report::DigestDiffers)?;
        Ok(false)
    }

    // Answers false when the copy is wrong.
    fn keep_up(&mut self) -> Result<bool, Failure> {
        if let Some(over) = self.ending.take() {
            if let Some(world) = self.world.take() {
                world.end(&mut self.program)?;
            }
            if over.check != 0 {
                self.tell(Report::Strayed(over.check))?;
                return Ok(false);
            }
            self.is_over = true;
        }
        while let Some(world) = &mut self.world
            && let Some(position) = world.follow(&mut self.program, &mut self.log, &self.history)?
            && world.park(&mut self.program)?
        {
            let snapshot = world.capture(&mut self.program)?;
            world.resume(&mut self.program)?;
            let digest = digest_of(&mut self.program, snapshot)?;
            self.program.handle(Opcode::Close, snapshot)?;
            self.copying.replayed = Some((position, digest));
            self.tell(Report::Reached(first_bits(&digest)))?;
        }
        Ok(self.agree()? && self.adopt()?)
    }

    // An imported snapshot is the base once the kept log has its `Start` and the replay is past it.
    fn adopt(&mut self) -> Result<bool, Failure> {
        let whole = self.history.whole;
        let world = self.world.as_ref();
        let Some(next) = self.next.take_if(|next| {
            let position = next.checkpoint.position;
            whole > position && world.is_none_or(|world| world.is_past(position))
        }) else {
            return Ok(true);
        };
        let Checkpoint {
            position, digest, ..
        } = next.checkpoint;
        let is_first = self.base.is_none();
        self.rebase(next.checkpoint)?;
        if let Some(peer) = &mut self.peer {
            peer.owes_digest = Some((position, digest));
        }
        if !is_first {
            return Ok(true);
        }
        if self.copying.kind == Standby::Replays {
            self.world = Some(World::replay(
                &mut self.program,
                &mut self.log,
                &self.history,
                &next.checkpoint,
            )?);
        }
        Ok(self
            .standby_term()
            .is_some_and(|(term, _)| self.member.hold(term, whole)))
    }

    fn speak_to_holder(&mut self, now: u64, term: u64) -> Result<(), Broken> {
        let Some(peer) = &mut self.peer else {
            return Ok(());
        };
        while self.link.is_free(now, &mut self.host)? {
            let message = if peer.owes_hello {
                peer.owes_hello = false;
                Message::Hello(self.me)
            } else if let Some((position, digest)) = peer.owes_digest.take() {
                Message::Digest {
                    term,
                    position,
                    digest,
                }
            } else if let Some(acknowledgement) = self.member.acknowledgement()
                && (acknowledgement.held > peer.acknowledged || now >= self.sign_at)
            {
                peer.acknowledged = acknowledgement.held;
                Message::Acknowledgement(acknowledgement)
            } else {
                break;
            };
            self.link.send(now, &mut self.host, message)?;
            self.sign_at = now + SIGN_NS;
        }
        // One that holds nothing yet has no sign of life to give.
        if now >= self.sign_at {
            self.sign_at = now + SIGN_NS;
        }
        Ok(())
    }

    // `released` is all that this machine ever told the lost primary it holds.
    pub(super) fn take_over(&mut self, now: u64, term: u64, released: u64) -> Result<(), Failure> {
        self.leave_peer();
        if !self.agree()? {
            return Err(Failure::Child);
        }
        self.adopt()?;
        self.history.cut(released);
        let mut check = self.ending.take().map(|over| over.check);
        if self.is_over {
            check = Some(0);
        }
        if check.is_none() {
            let mut world = match self.world.take() {
                Some(world) => world,
                None => {
                    let base = self.base.as_ref().ok_or(Failure::Child)?;
                    World::replay(&mut self.program, &mut self.log, &self.history, base)?
                }
            };
            let (later, over) = world.catch_up(&mut self.program, &mut self.log, &self.history)?;
            self.copying.replayed = later.or(self.copying.replayed);
            check = match over {
                Some(over) => Some(over.check),
                None if world.take_over(&mut self.program)? => None,
                None => Some(world.finish(&mut self.program)?.check),
            };
            self.world = Some(world);
        }
        self.tell(Report::Granted(term))?;
        // No other machine gets this term, so one with a wrong copy can only stop.
        if let Some(check) = check.filter(|&check| check != 0) {
            self.tell(Report::Strayed(check))?;
            return Err(Failure::Child);
        }
        if !self.agree()? {
            return Err(Failure::Child);
        }
        if let Some(next) = self.next.take() {
            self.program
                .handle(Opcode::Close, next.checkpoint.snapshot)?;
        }
        if check.is_none() {
            // The lost primary can have asked for a checkpoint, and the world can be parked there.
            self.stage = Stage::Asking;
            self.probes = true;
            self.announce_at = now;
            // The world may end without another checkpoint, and then this is its last.
            if let Some((_, last)) = self.copying.replayed {
                self.tell(Report::Digest(first_bits(&last)))?;
            }
            return Ok(());
        }
        // The world had ended before its machine was lost, so there is only its log to check.
        if let Some(world) = self.world.take() {
            world.end(&mut self.program)?;
        }
        self.is_over = true;
        for report in [Report::Digest, Report::Replayed] {
            match self.replay_again()? {
                Ok(digest) => self.tell(report(first_bits(&digest)))?,
                Err(check) => {
                    self.tell(Report::Strayed(check))?;
                    return Err(Failure::Child);
                }
            }
        }
        Ok(())
    }
}
