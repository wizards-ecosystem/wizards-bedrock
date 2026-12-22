use native_abi::message::{BYTE_CAPACITY, BYTES, BYTES_AT, REPLY};
use native_abi::replay::START_BYTES;
use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::replayed::{CALLS, MESSAGE_BYTES, Report};
use native_abi::{Call, PAGE_BYTES, wait};
use witness_rt::SharedMemory;

use crate::boot_program::{BootProgram, Failure};
use crate::describe;
use crate::recording::digest;
use crate::replay_supervisor::Stop;
use crate::replaying::{Log, TURN_PAGES, end, start};

// Past the two logs of `SPARE_PAGES`, which are longer.
const NEAR: u32 = 8;
const FAR: u32 = 9;
// More than one round of the calling program writes, which must find room before the next call.
const STREAM_PAGES: u32 = 4;
const CAPACITY: u64 = (TURN_PAGES + STREAM_PAGES) as u64 * PAGE_BYTES as u64;
const WRAPS: u64 = 4;
const LONGEST_PART: u64 = 1500;

// A log handed to a replay that runs behind its recording, as another machine would get it: in parts
// cut without regard to records, into memory of its own that the replay gives back as it reads.
struct Feed<'a> {
    from: &'a SharedMemory,
    into: Log,
    log: u64,
    handed: u64,
    consumed: u64,
}

pub(super) fn follow(program: &mut BootProgram, snapshot: u64) -> Result<(), Stop> {
    let near = Log::open(program, NEAR, STREAM_PAGES)?;
    let mut far = Log::open(program, FAR, STREAM_PAGES)?;
    let link = program.handle(Opcode::ChannelCreate, 0)?;
    let run = start(program, snapshot, &near, link.extra, 0)?;
    let mut first = [0; START_BYTES];
    near.bytes.read(0, &mut first);
    far.bytes.write(0, &first);
    let behind = start(program, snapshot, &far, 0, flags::REPLAY)?;
    let mut feed = Feed {
        from: &near.bytes,
        into: far,
        log: behind.log,
        handed: START_BYTES as u64,
        consumed: 0,
    };
    for _ in 0..CALLS {
        let right = receive(program, link.value)?;
        // The log up to a call is the root's before the call is.
        let written = advance(program, run.log, feed.handed, u64::MAX)?;
        feed.hand(program, written)?;
        advance(program, run.log, written, u64::MAX)?;
        answer(program, right)?;
    }
    let captured = digest(program, run.world)?.ok_or(Failure::Child)?;
    let recorded = end(program, run, feed.handed)?;
    if recorded.log.check != 0
        || recorded.ending.0 != wait::EXITED
        || !matches!(Report::decode(recorded.ending.1), Some(Report::Called(_)))
        || recorded.log.bytes < WRAPS * CAPACITY
    {
        return Err(Failure::Child.into());
    }
    feed.hand(program, recorded.log.bytes)?;
    if digest(program, behind.world)? != Some(captured)
        || !end(program, behind, recorded.log.bytes)?.repeats(&recorded)
    {
        return Err(Stop::Found(Report::Behind));
    }
    program.handle(Opcode::Close, link.value)?;
    Ok(())
}

impl Feed<'_> {
    fn hand(&mut self, program: &mut BootProgram, end: u64) -> Result<(), Stop> {
        while self.handed < end {
            let part = (draw(program)? % LONGEST_PART + 1).min(end - self.handed);
            // The replay still has a whole turn in hand when it is this far behind, so it goes on.
            while self.handed + part - self.consumed > CAPACITY {
                self.consumed = self.advance(program, self.consumed)?;
            }
            let mut bytes = [0; LONGEST_PART as usize];
            let bytes = &mut bytes[..part as usize];
            let at = self.handed % CAPACITY;
            let (straight, wrapped) = bytes.split_at_mut((CAPACITY - at).min(part) as usize);
            for (at, run) in [(at as usize, straight), (0, wrapped)] {
                self.from.read(at, run);
                self.into.bytes.write(at, run);
            }
            self.handed += part;
            self.consumed = self.advance(program, u64::MAX)?;
        }
        Ok(())
    }

    fn advance(&self, program: &mut BootProgram, after: u64) -> Result<u64, Stop> {
        match advance(program, self.log, self.handed, after) {
            Err(Failure::Refused(Opcode::LogAdvance, status::DEAD)) => {
                Err(Stop::Found(Report::Behind))
            }
            answer => Ok(answer?),
        }
    }
}

fn advance(program: &mut BootProgram, log: u64, position: u64, after: u64) -> Result<u64, Failure> {
    Ok(program
        .session
        .submit(Submission {
            second: after,
            ..Submission::about(Opcode::LogAdvance, 0, log, position)
        })?
        .value)
}

fn receive(program: &mut BootProgram, from: u64) -> Result<u64, Failure> {
    describe(&mut program.data, BYTE_CAPACITY, MESSAGE_BYTES);
    if witness_rt::call_with(Call::Receive, [from, 0, 0, u64::MAX, 0]) != u64::from(status::OK) {
        return Err(Failure::Child);
    }
    let mut right = [0; 8];
    program.data.read(REPLY, &mut right);
    Ok(u64::from_le_bytes(right))
}

fn answer(program: &mut BootProgram, right: u64) -> Result<(), Failure> {
    let word = draw(program)?.to_le_bytes();
    describe(&mut program.data, BYTES, word.len());
    program.data.write(BYTES_AT, &word);
    program.handle(Opcode::Reply, right)?;
    Ok(())
}

fn draw(program: &mut BootProgram) -> Result<u64, Failure> {
    let mut word = [0; 8];
    program
        .session
        .submit(Submission::simple(Opcode::Random, 0, 0).bytes(0, 0, word.len() as u32))?;
    program.data.read(0, &mut word);
    Ok(u64::from_le_bytes(word))
}
