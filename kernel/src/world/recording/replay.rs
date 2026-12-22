use core::fmt;
use core::num::NonZeroU64;
use core::sync::atomic::Ordering;

use native_abi::message::{BYTES, FLAGS_AT, HANDLES, REPLY};
use native_abi::replay::{
    self, Event, HEADER_BYTES, INBOUND_HEADER, Kind, LOG_BYTES, RECORD_BYTES, Record, Start, check,
};
use native_abi::ring::status;
use native_abi::{Call, Rights, wait};
use wost::mm;
use wost::mm::pool::{self, Refused};
use wost::sync::{Leaf, SpinLock};

use super::{COPY_CHUNK, Direction, Held, Inbound, Recording, Stage, Writer, hold};
use crate::arena::Local;
use crate::channel::{self, Endpoint, Peer};
use crate::process::SpawnRefusal;
use crate::thread::ThreadContext;
use crate::timepage::WorldClock;
use crate::world::{World, current_is_dying, registry, restoring};

// The next record, copied out of the root's memory once: the root can still write that memory, so
// every check and every use is of this copy.
pub(super) struct Next {
    bytes: [u8; RECORD_BYTES],
    // 0 while no record is held.
    length: usize,
}

impl Next {
    pub(super) const EMPTY: Self = Self {
        bytes: [0; RECORD_BYTES],
        length: 0,
    };
}

// Records hold the world key and random bytes, which never print.
impl fmt::Debug for Next {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Next")
            .field("length", &self.length)
            .finish_non_exhaustive()
    }
}

// What the log says came from outside at this point, or how the world was refused it.
#[derive(Clone, Copy)]
pub(crate) struct Supplied {
    pub(crate) status: u32,
    pub(crate) value: u64,
    pub(crate) extra: u64,
    pub(crate) flags: u32,
    pub(crate) bytes: usize,
    pub(crate) is_call: bool,
}

fn word(bytes: &[u8], at: usize) -> u32 {
    bytes
        .get(at..)
        .and_then(|bytes| bytes.first_chunk())
        .map_or(0, |word| u32::from_le_bytes(*word))
}

// A recording whose log is read instead of written.
#[derive(Clone, Copy)]
pub(crate) struct Replaying(Recording);

impl Recording {
    // Asked again after each record and each wait, since a taken over replay ends with its last one.
    pub(crate) fn replaying(self) -> Option<Replaying> {
        match self.direction {
            Direction::Record => None,
            Direction::Replay => match hold(self.owner, self.log) {
                Some(log) if log.went_live() => None,
                _ => Some(Replaying(self)),
            },
        }
    }

    // The clone a replay starts from, read before its world exists; `None` for a recording.
    pub(in crate::world) fn begin(self) -> Result<Option<Start>, u32> {
        let Some(replay) = self.replaying() else {
            return Ok(None);
        };
        let log = replay.log().ok_or(status::DEAD)?;
        let start = log
            .look(|event| match event {
                Event::Start(start) => Some(start),
                _ => None,
            })
            .filter(|start| {
                let first = log.writer().sequence;
                // The upper half is refused, so no log runs out of numbers.
                (first == NonZeroU64::MIN || start.goes_on && first.leading_zeros() != 0)
                    && start.ring == native_abi::ring::VERSION
                    && u64::from(start.entry) == native_abi::entry::VERSION
                    && start.time_page == native_abi::timepage::VERSION
            })
            .ok_or(status::DENIED)?;
        log.pass();
        self.publish(&log);
        Ok(Some(start))
    }

    // A replay ends where its log does, so its thread waits here for the ending it will be held to.
    pub(crate) fn await_ending(self, context: &mut ThreadContext) {
        if let Some(log) = self.replaying().and_then(Replaying::log)
            && log.await_turn(context)
            && !log.went_live()
            && log.is_cut()
        {
            log.kill();
        }
    }
}

impl Replaying {
    fn log(self) -> Option<Held> {
        hold(self.0.owner, self.0.log)
    }

    fn look<R>(self, read: impl FnOnce(Event<'_>) -> Option<R>) -> Option<R> {
        self.log()?.look(read)
    }

    pub(crate) fn outside(self) -> Option<Local<Endpoint>> {
        let (endpoint, _) = self.log()?.writer().outside?;
        Some(endpoint)
    }

    // Passes the record of a world that went on from a snapshot of its checkpoint, which must say what
    // this one could say of itself. `None` in a world that stopped.
    pub(super) fn follow(self, context: &mut ThreadContext, clock: &WorldClock) -> Option<bool> {
        let log = self.log()?;
        self.0.publish(&log);
        if !log.await_turn(context) {
            return None;
        }
        if log.went_live() {
            return Some(false);
        }
        let mut logged = log.look(|event| match event {
            Event::Start(start) => Some(start),
            _ => None,
        });
        let Some(logged) = &mut logged else {
            return Some(false);
        };
        let mut own = log.going_on(context, clock, logged.snapshot);
        let agrees = own.as_ref() == Some(&*logged);
        if let Some(own) = &mut own {
            mm::wipe(&mut own.key);
        }
        mm::wipe(&mut logged.key);
        if current_is_dying() {
            return None;
        }
        if !agrees {
            log.refuse(check::KIND);
            return None;
        }
        log.pass();
        Some(true)
    }

    // As `Recording::turn`: the log says what time it is, and a thread that had to wait does not.
    // `None` when the log was taken over and holds no further time.
    pub(super) fn turn(self, context: &mut ThreadContext, clock: &WorldClock) -> Option<bool> {
        let Some(log) = self.log() else {
            return Some(false);
        };
        self.0.publish(&log);
        if !log.await_turn(context) {
            return Some(false);
        }
        if log.went_live() {
            return None;
        }
        let served = log.look(|event| match event {
            Event::Time(now_ns) => Some(now_ns),
            _ => None,
        });
        Some(match served {
            Some(now_ns) if clock.serve(now_ns) => {
                log.pass();
                true
            }
            Some(_) => {
                log.refuse(check::TIME);
                false
            }
            None => {
                log.refuse(check::KIND);
                false
            }
        })
    }

    // What the kernel is about to tell the world must be what the log says it was told.
    pub(super) fn agree(self, kind: Kind, payload: &[u8], inbound: Option<Inbound<'_>>) {
        if current_is_dying() {
            return;
        }
        let Some(log) = self.log() else {
            return;
        };
        if log.load() {
            match log.compare(kind, payload, inbound) {
                Ok(()) => log.pass(),
                Err(reason) => log.refuse(reason),
            }
        }
    }

    // The log holds a message this world had no room for.
    pub(crate) fn reject(self) {
        if let Some(log) = self.log() {
            log.stop(check::FORMAT);
        }
    }

    // `None` where the log tells the world nothing yet.
    pub(crate) fn supplied(self) -> Option<Supplied> {
        self.look(|event| {
            let (status, inbound, sizes) = match event {
                Event::Completion { entry, inbound, .. } => {
                    (entry.status, inbound, (entry.value, entry.extra))
                }
                Event::Return { value, inbound, .. } => {
                    let sizes = (word(inbound, BYTES).into(), word(inbound, HANDLES).into());
                    (u32::try_from(value).ok()?, inbound, sizes)
                }
                _ => return None,
            };
            Some(Supplied {
                status,
                value: sizes.0,
                extra: sizes.1,
                flags: word(inbound, FLAGS_AT),
                bytes: inbound.len().saturating_sub(INBOUND_HEADER),
                is_call: word(inbound, REPLY) != 0 || word(inbound, REPLY + 4) != 0,
            })
        })
    }

    // The bytes of the supplied message from `at` on.
    pub(crate) fn message(self, at: usize, into: &mut [u8]) -> bool {
        self.look(|event| {
            let (Event::Completion { inbound, .. } | Event::Return { inbound, .. }) = event else {
                return None;
            };
            let bytes = inbound.get(INBOUND_HEADER + at..)?.get(..into.len())?;
            into.copy_from_slice(bytes);
            Some(())
        })
        .is_some()
    }

    pub(crate) fn random(self, into: &mut [u8]) -> bool {
        self.look(|event| match event {
            Event::Random(bytes) if bytes.len() == into.len() => {
                into.copy_from_slice(bytes);
                Some(())
            }
            _ => None,
        })
        .is_some()
    }

    pub(crate) fn replied(self) -> Option<u32> {
        self.look(|event| match event {
            Event::Reply(status) => Some(status),
            _ => None,
        })
    }

    // The pending slot of the read that completes next. No read times out, so a log that says one did
    // answers none.
    pub(crate) fn completed_slot(self) -> Option<usize> {
        self.look(|event| match event {
            Event::Completion { entry, slot, .. } if entry.status != status::TIMED_OUT => {
                usize::try_from(slot).ok()?.checked_sub(1)
            }
            _ => None,
        })
    }

    pub(crate) fn returns(self) -> bool {
        self.look(|event| matches!(event, Event::Return { .. }).then_some(()))
            .is_some()
    }

    // A refusal that free frames, another holder or a caller's own chain of calls decided. It changed
    // nothing then, so the replay repeats it and executes nothing.
    pub(crate) fn withheld(self) -> Option<u32> {
        self.look(|event| match event {
            Event::Completion { entry, slot: 0, .. } => Some(entry.status)
                .filter(|status| matches!(*status, status::NO_MEMORY | status::BUSY)),
            Event::Return {
                call: Call::Call,
                value,
                ..
            } => u32::try_from(value)
                .ok()
                .filter(|status| matches!(*status, status::NO_MEMORY | status::LIMIT)),
            _ => None,
        })
    }
}

impl Held {
    // Whether the world writes the log. A taken over one turns the moment its last record is used, and
    // then all of the log's memory is room, so the turn it is in has what it may still append.
    fn went_live(&self) -> bool {
        let Writer {
            world,
            stage,
            position,
            ..
        } = self.writer();
        match stage {
            Stage::Live => return true,
            Stage::Fed | Stage::Claimed => return false,
            Stage::Final => {}
        }
        // The teardown settles what was pending after the last record.
        if self.ended.load(Ordering::Acquire) {
            return false;
        }
        if position != self.acknowledged.load(Ordering::Acquire)
            || self.check.load(Ordering::Acquire) != 0
        {
            return false;
        }
        if let Some(clock) = world.and_then(registry::clock) {
            clock.go_on();
        }
        let mut writer = self.writer.lock_leaf();
        writer.stage = Stage::Live;
        writer.open = true;
        true
    }

    // Names what the world needs from the root before it can go on, for one caller at a time.
    pub(crate) fn claim(
        &self,
        is_connected: bool,
    ) -> Result<Option<(Local<Endpoint>, Rights)>, u32> {
        if self.next.is_none() {
            return Err(status::DENIED);
        }
        if self.closed.load(Ordering::Acquire)
            || self.ended.load(Ordering::Acquire)
            || self.check.load(Ordering::Acquire) != 0
        {
            return Err(status::DEAD);
        }
        let mut writer = self.writer.lock_leaf();
        let outside = writer.outside;
        if outside.is_some() != is_connected {
            return Err(status::DENIED);
        }
        if writer.stage != Stage::Fed {
            return Err(status::BUSY);
        }
        writer.stage = Stage::Claimed;
        Ok(outside)
    }

    pub(crate) fn unclaim(&self) {
        self.writer.lock_leaf().stage = Stage::Fed;
    }

    // Gives the world's outside endpoint the peer of `from`, an endpoint of `owner`. The log answers
    // for it until its last record.
    pub(crate) fn connect(
        &self,
        context: &mut ThreadContext,
        owner: &World,
        from: Local<Endpoint>,
        outside: Local<Endpoint>,
    ) -> Result<(), u32> {
        let node = self.writer().world.ok_or(status::DEAD)?;
        let world = restoring(node).map_err(|refusal| match refusal {
            SpawnRefusal::Busy => status::BUSY,
            _ => status::DEAD,
        })?;
        let mut earmark =
            pool::earmark(context, owner.arena(), 1).map_err(|refused| match refused {
                Refused::Stale => status::DEAD,
                _ => status::NO_MEMORY,
            })?;
        let from = Peer {
            world: owner.node(),
            endpoint: from,
        };
        channel::connect(&mut earmark, &world, from, outside)
            .then_some(())
            .ok_or(status::DEAD)
    }

    // The root hands over nothing past the position this returns; what follows it is the world's.
    pub(crate) fn finish(&self) -> u64 {
        let end = {
            let mut writer = self.writer.lock_leaf();
            writer.stage = Stage::Final;
            self.acknowledged.load(Ordering::Acquire)
        };
        self.room.wake_all();
        end
    }

    fn is_final(&self) -> bool {
        self.writer().stage == Stage::Final
    }

    fn read(&self, at: u64, into: &mut [u8]) {
        let Some(memory) = self.owner.memories.hold(self.memory) else {
            panic!("a log outlived its memory");
        };
        let offset = at % self.capacity;
        let first =
            usize::try_from(self.capacity - offset).map_or(into.len(), |n| n.min(into.len()));
        let (first, wrapped) = into.split_at_mut(first);
        assert!(
            memory.read(offset, first) && memory.read(0, wrapped),
            "a log's memory refused a read inside it"
        );
    }

    // Whether the root handed over everything up to the record that closes this turn: its next
    // `Time`, `Return` or `End`, or a `Start`, which the world passes before it waits for the `Time`
    // behind it. Only a guess of when to go on, since the root can still change what
    // it reads. More bytes than any turn takes, or a header no kernel wrote, are left to `load`.
    fn has_turn(&self, end: u64) -> bool {
        let from = self.writer().position;
        let is_ample = end.saturating_sub(from) >= LOG_BYTES as u64;
        let mut at = from;
        while at - from < LOG_BYTES as u64 {
            let mut header = [0; HEADER_BYTES];
            let left = end.saturating_sub(at);
            if left < HEADER_BYTES as u64 {
                return is_ample;
            }
            self.read(at, &mut header);
            let Some((kind, length)) = Record::head(&header) else {
                return true;
            };
            if length > RECORD_BYTES {
                return true;
            }
            if left < length as u64 {
                return is_ample;
            }
            if matches!(kind, Kind::Start | Kind::Return | Kind::End)
                || (kind == Kind::Time && at != from)
            {
                return true;
            }
            at += length as u64;
        }
        true
    }

    // `false` in a dying world, or once the root closed the log. A final log may end inside the turn.
    fn await_turn(&self, context: &mut ThreadContext) -> bool {
        let is_closed = || self.closed.load(Ordering::Acquire);
        loop {
            if is_closed() || current_is_dying() {
                return false;
            }
            let seen = self.acknowledged.load(Ordering::Acquire);
            if self.is_final() || self.has_turn(seen) {
                return true;
            }
            self.room.wait_unless(context, || {
                self.acknowledged.load(Ordering::Acquire) != seen || is_closed() || self.is_final()
            });
        }
    }

    // `false` once the replay stopped, or for a next record that stops it.
    fn load(&self) -> bool {
        let Some(next) = &self.next else {
            return false;
        };
        if self.check.load(Ordering::Acquire) != 0 || self.ended.load(Ordering::Acquire) {
            return false;
        }
        if next.lock_leaf().length != 0 {
            return true;
        }
        match self.fetch(next) {
            Ok(()) => true,
            Err(reason) => {
                self.stop(reason);
                false
            }
        }
    }

    fn fetch(&self, next: &SpinLock<Leaf, Next>) -> Result<(), u64> {
        let writer = self.writer();
        let handed = self.acknowledged.load(Ordering::Acquire);
        let left = handed.saturating_sub(writer.position);
        if left < HEADER_BYTES as u64 {
            return Err(check::FORMAT);
        }
        let mut header = [0; HEADER_BYTES];
        self.read(writer.position, &mut header);
        let length = Record::head(&header)
            .map(|(_, length)| length)
            .filter(|&length| length <= RECORD_BYTES && length as u64 <= left)
            .ok_or(check::FORMAT)?;
        next.lock_leaf().bytes[..HEADER_BYTES].copy_from_slice(&header);
        let mut chunk = [0; COPY_CHUNK];
        let mut done = HEADER_BYTES;
        while done < length {
            let run = &mut chunk[..COPY_CHUNK.min(length - done)];
            self.read(writer.position + done as u64, run);
            next.lock_leaf().bytes[done..done + run.len()].copy_from_slice(run);
            done += run.len();
        }
        mm::wipe(&mut chunk);
        let sequence = {
            let next = next.lock_leaf();
            Record::read(&next.bytes[..length])
                .filter(|&record| Event::decode(record).is_some())
                .map(|record| record.sequence)
                .ok_or(check::FORMAT)?
        };
        if writer.position == 0 {
            self.writer.lock_leaf().sequence = sequence;
        } else if sequence != writer.sequence {
            return Err(check::SEQUENCE);
        }
        next.lock_leaf().length = length;
        Ok(())
    }

    // `read` runs under a leaf lock, so it only copies out.
    fn look<R>(&self, read: impl FnOnce(Event<'_>) -> Option<R>) -> Option<R> {
        if !self.load() {
            return None;
        }
        let next = self.next.as_ref()?.lock_leaf();
        read(Event::decode(Record::read(&next.bytes[..next.length])?)?)
    }

    fn pass(&self) {
        let Some(next) = &self.next else {
            return;
        };
        let length = {
            let mut next = next.lock_leaf();
            let length = core::mem::take(&mut next.length);
            mm::wipe(&mut next.bytes[..length]);
            length
        };
        let mut writer = self.writer.lock_leaf();
        writer.position += length as u64;
        writer.sequence = writer.sequence.saturating_add(1);
        writer.captured = None;
    }

    fn compare(&self, kind: Kind, payload: &[u8], inbound: Option<Inbound<'_>>) -> Result<(), u64> {
        let next = self.next.as_ref().ok_or(check::KIND)?;
        let differs = match kind {
            Kind::Return => check::RETURN,
            Kind::Reply => check::REPLY,
            _ => check::COMPLETION,
        };
        let spans = inbound.map_or([0..0, 0..0], |inbound| inbound.spans());
        let mut at = HEADER_BYTES + payload.len();
        {
            let next = next.lock_leaf();
            let record = Record::read(&next.bytes[..next.length]).ok_or(check::FORMAT)?;
            if record.kind != kind {
                return Err(check::KIND);
            }
            if next.length != at + spans[0].len() + spans[1].len()
                || !record.payload.starts_with(payload)
            {
                return Err(differs);
            }
        }
        let Some(Inbound { queue, .. }) = inbound else {
            return Ok(());
        };
        let mut chunk = [0; COPY_CHUNK];
        for mut span in spans {
            while !span.is_empty() {
                let bytes = &mut chunk[..COPY_CHUNK.min(span.len())];
                assert!(
                    queue.read_buffer(span.start, bytes),
                    "a delivered message lay outside buffer 0"
                );
                if next.lock_leaf().bytes[at..at + bytes.len()] != *bytes {
                    return Err(differs);
                }
                at += bytes.len();
                span.start += bytes.len();
            }
        }
        Ok(())
    }

    // A killed recording may end anywhere, so there the replay is killed too. Anything else that the
    // world did not expect stops it.
    fn refuse(&self, reason: u64) {
        if self.is_cut() {
            self.kill();
        } else {
            self.stop(reason);
        }
    }

    fn is_cut(&self) -> bool {
        self.look(|event| match event {
            Event::End {
                kind: wait::KILLED, ..
            } => Some(()),
            _ => None,
        })
        .is_some()
    }

    // The first failure stands, and a stopped world never enters ring 3 again.
    fn stop(&self, reason: u64) {
        let _ = self
            .check
            .compare_exchange(0, reason, Ordering::AcqRel, Ordering::Acquire);
        self.kill();
    }

    fn kill(&self) {
        let world = self.writer().world;
        if let Some(world) = world {
            crate::world::kill(world);
        }
    }

    // A replay the root killed first ends early and agrees with what it read.
    pub(super) fn conclude(&self, kind: u64, detail: u64) {
        let is_followed = self.has_turn(self.acknowledged.load(Ordering::Acquire))
            || (self.is_final() && kind != wait::KILLED);
        if self.check.load(Ordering::Acquire) != 0 || !is_followed {
            return;
        }
        match self.look(|event| Some(event == Event::End { kind, detail })) {
            Some(true) => self.pass(),
            Some(false) if kind != wait::KILLED => self.stop(check::ENDING),
            Some(false) | None => {}
        }
    }
}

const _: () = assert!(
    replay::TURN_BYTES + replay::TIME_BYTES <= LOG_BYTES,
    "a log holds any turn and the record that closes it"
);
