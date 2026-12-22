use native_abi::PAGE_BYTES;
use native_abi::replay::Kind;
use native_abi::ring::{Opcode, Submission, flags, status};
use witness_rt::SharedMemory;

use crate::boot_program::{BootProgram, Failure};
use crate::network_link;
use crate::recording::{answered, digest_of, freeze};
use crate::replaying::{Log, Run, Shape, TURN_PAGES, snapshot, start};
use crate::takeover_history::{History, Misfit};
use crate::{SERVER, durable_link};

pub(super) type Digest = [u8; 32];
// Where a replay passed a checkpoint, and the digest there.
pub(super) type Reached = Option<(u64, Digest)>;

const LOG_PAGES: u32 = 1024;
const CAPACITY: u64 = LOG_PAGES as u64 * PAGE_BYTES as u64;
// The window's first log would lie over the link to the driver.
const INDEX: u32 = 1;
const _: () = assert!(
    network_link::END <= SharedMemory::WINDOW.start + CAPACITY,
    "the log lies over the link to the driver"
);
const CHUNK: usize = 4096;

pub(super) fn open_log(program: &mut BootProgram) -> Result<Log, Failure> {
    Log::open(program, INDEX, LOG_PAGES - TURN_PAGES)
}

// A snapshot taken where the world's whole log has a `Start` at `position`, and its digest.
#[derive(Clone, Copy)]
pub(super) struct Checkpoint {
    pub(super) snapshot: u64,
    pub(super) position: u64,
    pub(super) digest: Digest,
}

impl Checkpoint {
    // The server before it has served anybody.
    pub(super) fn first(program: &mut BootProgram) -> Result<Self, Failure> {
        let server = Shape {
            frames: durable_link::SERVER_FRAMES,
            argument: SERVER,
            stack_pages: durable_link::STACK_PAGES,
        };
        let snapshot = snapshot(program, server)?;
        Self::of(program, snapshot, 0)
    }

    pub(super) fn of(
        program: &mut BootProgram,
        snapshot: u64,
        position: u64,
    ) -> Result<Self, Failure> {
        Ok(Self {
            snapshot,
            position,
            digest: digest_of(program, snapshot)?,
        })
    }
}

// How a log ended: what check of a replay did not hold, 0 for none.
#[derive(Clone, Copy)]
pub(super) struct Over {
    pub(super) check: u64,
}

// Live or a replay. The kernel counts from the `Start` its log begins with, which lies at `origin`.
pub(super) struct World {
    run: Run,
    // This machine's end of the channel once the world is live.
    pub(super) channel: Option<u64>,
    origin: u64,
    // The kernel's position when last looked at.
    seen: u64,
    // Up to where this machine has copied a live world's log, or has handed a replay's over.
    done: u64,
    // The next checkpoint a replay goes on from.
    stop: Option<u64>,
}

impl World {
    pub(super) fn record(
        program: &mut BootProgram,
        log: &Log,
        base: &Checkpoint,
    ) -> Result<Self, Failure> {
        let channel = program.handle(Opcode::ChannelCreate, 0)?;
        Ok(Self {
            run: start(program, base.snapshot, log, channel.extra, 0)?,
            channel: Some(channel.value),
            origin: base.position,
            seen: 0,
            done: 0,
            stop: None,
        })
    }

    pub(super) fn replay(
        program: &mut BootProgram,
        log: &mut Log,
        history: &History,
        base: &Checkpoint,
    ) -> Result<Self, Failure> {
        let mut world = Self {
            run: Run {
                world: 0,
                log: 0,
                process: 0,
            },
            channel: None,
            origin: base.position,
            seen: 0,
            done: 0,
            stop: None,
        };
        // The kernel reads the `Start` before there is a world.
        let (_, end) = history.whole_record(base.position).ok_or(Failure::Child)?;
        world.hand(log, history, end);
        world.run = start(program, base.snapshot, log, 0, flags::REPLAY)?;
        Ok(world)
    }

    pub(super) const fn awaited(&self) -> (u64, u64, u64) {
        (self.run.log, self.done, self.seen)
    }

    pub(super) fn saw(&mut self, position: u64) {
        self.seen = position;
    }

    const fn passed(&self) -> u64 {
        self.origin + self.done
    }

    // Whether a replay has gone on from the checkpoint at `position`.
    pub(super) fn is_past(&self, position: u64) -> bool {
        self.passed() > position && self.stop.is_none_or(|stop| stop > position)
    }

    fn look(&mut self, program: &mut BootProgram) -> Result<(), Failure> {
        let (log, done, _) = self.awaited();
        self.seen = program
            .session
            .submit(Submission {
                second: u64::MAX,
                ..Submission::about(Opcode::LogAdvance, 0, log, done)
            })?
            .value;
        Ok(())
    }

    // Answers where a live world's log ends. The kernel gets the copied room back at the next look.
    pub(super) fn copy(
        &mut self,
        program: &mut BootProgram,
        log: &Log,
        history: &mut History,
    ) -> Result<u64, Failure> {
        self.look(program)?;
        let mut bytes = [0; CHUNK];
        while self.done < self.seen && history.room() != 0 {
            let at = self.done % CAPACITY;
            let count = (self.seen - self.done)
                .min(CAPACITY - at)
                .min(history.room())
                .min(CHUNK as u64) as usize;
            log.bytes.read(at as usize, &mut bytes[..count]);
            history
                .append(&bytes[..count])
                .map_err(|Misfit| Failure::Child)?;
            self.done += count as u64;
        }
        Ok(self.origin + self.seen)
    }

    fn hand(&mut self, log: &mut Log, history: &History, end: u64) {
        let mut bytes = [0; CHUNK];
        while self.origin + self.done < end {
            let at = self.done % CAPACITY;
            let left = (end - self.origin - self.done)
                .min(CAPACITY - at)
                .min(CHUNK as u64) as usize;
            let count = history.read(self.origin + self.done, &mut bytes[..left]);
            if count == 0 {
                return;
            }
            log.bytes.write(at as usize, &bytes[..count]);
            self.done += count as u64;
        }
    }

    // Hands over records up to the next checkpoint and answers where it lies once parked there.
    pub(super) fn follow(
        &mut self,
        program: &mut BootProgram,
        log: &mut Log,
        history: &History,
    ) -> Result<Option<u64>, Failure> {
        let mut end = self.passed();
        while self.stop.is_none()
            && let Some((kind, next)) = history.whole_record(end)
            && next - self.origin <= self.seen + CAPACITY
        {
            if kind == Kind::Start {
                self.stop = Some(end);
            }
            end = next;
        }
        self.hand(log, history, end);
        self.look(program)?;
        Ok(self.stop.filter(|&stop| stop == self.origin + self.seen))
    }

    // For a replay whose log shows it at a checkpoint. Answers false if it left the log there.
    pub(super) fn park(&self, program: &mut BootProgram) -> Result<bool, Failure> {
        match self.freeze(program) {
            Ok(()) => Ok(true),
            Err(Failure::Refused(_, status::DEAD)) => Ok(false),
            Err(failure) => Err(failure),
        }
    }

    // For a world that has said that it goes to a checkpoint.
    pub(super) fn freeze(&self, program: &mut BootProgram) -> Result<(), Failure> {
        freeze(program, self.run.world, 1)
    }

    // The same for one that may be there.
    pub(super) fn try_freeze(&self, program: &mut BootProgram) -> Result<bool, Failure> {
        match program.handle(Opcode::WorldFreeze, self.run.world) {
            Ok(_) => Ok(true),
            Err(Failure::Refused(_, status::BUSY | status::DEAD)) => Ok(false),
            Err(failure) => Err(failure),
        }
    }

    // Of a frozen world, which stays so.
    pub(super) fn capture(&self, program: &mut BootProgram) -> Result<u64, Failure> {
        Ok(program.handle(Opcode::WorldSnapshot, self.run.world)?.value)
    }

    pub(super) fn resume(&mut self, program: &mut BootProgram) -> Result<(), Failure> {
        self.stop = None;
        program.handle(Opcode::WorldResume, self.run.world)?;
        Ok(())
    }

    // Answers where the last checkpoint in the kept log lies and its digest, and how the log ended if it did.
    pub(super) fn catch_up(
        &mut self,
        program: &mut BootProgram,
        log: &mut Log,
        history: &History,
    ) -> Result<(Reached, Option<Over>), Failure> {
        let mut last = None;
        loop {
            if let Some(position) = self.follow(program, log, history)?
                && self.park(program)?
            {
                let snapshot = self.capture(program)?;
                self.resume(program)?;
                last = Some((position, digest_of(program, snapshot)?));
                program.handle(Opcode::Close, snapshot)?;
                continue;
            }
            if self.stop.is_none() && self.passed() == history.whole {
                return Ok((last, None));
            }
            if let Some(over) = self.moved(program)? {
                return Ok((last, Some(over)));
            }
        }
    }

    // Waits until the kernel's position moves or the log ends.
    fn moved(&mut self, program: &mut BootProgram) -> Result<Option<Over>, Failure> {
        let (log, done, seen) = self.awaited();
        let answer = answered(
            &mut program.session,
            Submission {
                second: seen,
                ..Submission::about(Opcode::LogAdvance, 0, log, done)
            },
        )?;
        match answer.status {
            status::OK => {
                self.seen = answer.value;
                Ok(None)
            }
            status::DEAD => Ok(Some(Over {
                check: answer.extra,
            })),
            code => Err(Failure::Refused(Opcode::LogAdvance, code)),
        }
    }

    pub(super) fn finish(&mut self, program: &mut BootProgram) -> Result<Over, Failure> {
        loop {
            if let Some(over) = self.moved(program)? {
                return Ok(over);
            }
        }
    }

    // Lets a replay that was handed all it will get go on live, with a new peer.
    pub(super) fn take_over(&mut self, program: &mut BootProgram) -> Result<bool, Failure> {
        let channel = program.handle(Opcode::ChannelCreate, 0)?;
        let taken = program.session.submit(Submission {
            second: channel.extra,
            ..Submission::about(Opcode::LogTakeOver, 0, self.run.log, 0)
        });
        match taken {
            Ok(taken) if taken.value == self.done => {
                self.channel = Some(channel.value);
                Ok(true)
            }
            Ok(_) => Err(Failure::Child),
            // The log held the world's end.
            Err(Failure::Refused(_, status::DEAD)) => {
                program.handle(Opcode::Close, channel.extra)?;
                program.handle(Opcode::Close, channel.value)?;
                Ok(false)
            }
            Err(failure) => Err(failure),
        }
    }

    pub(super) fn end(self, program: &mut BootProgram) -> Result<(), Failure> {
        match program.handle(Opcode::WorldKill, self.run.world) {
            Ok(_) | Err(Failure::Refused(_, status::DEAD)) => {}
            Err(failure) => return Err(failure),
        }
        let Run {
            world,
            log,
            process,
        } = self.run;
        for handle in [world, log, process].into_iter().chain(self.channel) {
            program.handle(Opcode::Close, handle)?;
        }
        Ok(())
    }
}
