use core::ops::Range;

use native_abi::replay::{Event, HEADER_BYTES, Start, check};
use native_abi::ring::Opcode;
use native_abi::wait;
use native_abi::witness::replayed::{Report, STOPS};
use witness_rt::SharedMemory;

use crate::boot_program::{BootProgram, Failure};
use crate::recording::{capture, digest, digest_of};
use crate::replay_supervisor::{SPARE_PAGES, Stop, find, send_late, toggle};
use crate::replaying::{Ended, Log, end, replay_from, start};

type Digest = [u8; 32];

// Where a start says when its world left the checkpoint.
const ORIGIN_AT: usize = 24;
const CHUNK: usize = 512;

// Where in the log its world goes on from a checkpoint, the snapshot taken there and its digest.
#[derive(Clone, Copy, Default)]
struct Stage {
    at: usize,
    record: u32,
    snapshot: u64,
    digest: Digest,
}

// A recorded world goes on from every checkpoint it stops at. Its log replays from its first record
// and from each later start, on the snapshot that this start names.
pub(super) fn go_on(program: &mut BootProgram, first: u64, log: &mut Log) -> Result<(), Stop> {
    let link = program.handle(Opcode::ChannelCreate, 0)?;
    let run = start(program, first, log, link.extra, 0)?;
    let mut captured = [(0, [0; 32]); STOPS];
    for stop in &mut captured {
        let snapshot = capture(program, run.world)?.ok_or(Failure::Child)?;
        *stop = (snapshot, digest_of(program, snapshot)?);
        program.handle(Opcode::WorldResume, run.world)?;
        send_late(program, link.value)?;
    }
    let recorded = end(program, run, 0)?;
    program.handle(Opcode::Close, link.value)?;
    if recorded.log.check != 0
        || recorded.ending.0 != wait::EXITED
        || !matches!(Report::decode(recorded.ending.1), Some(Report::Wandered(_)))
    {
        return Err(Failure::Child.into());
    }
    let length = usize::try_from(recorded.log.bytes).map_err(|_| Failure::Child)?;
    let mut stages = [Stage::default(); STOPS];
    let mut from = 0;
    for (stage, (snapshot, digest)) in stages.iter_mut().zip(captured) {
        let goes_on = |event: &Event<'_>| matches!(event, Event::Start(start) if start.goes_on);
        let (at, record) = find(&log.bytes, from..length, goes_on)?;
        from = at + HEADER_BYTES + Start::BYTES;
        *stage = Stage {
            at,
            record,
            snapshot,
            digest,
        };
    }
    follow(program, (first, 0), log, (&stages, &recorded))?;
    let mut rest = Log::open(program, 1, SPARE_PAGES)?;
    for (index, stage) in stages.iter().enumerate() {
        copy(&log.bytes, stage.at..length, &mut rest.bytes);
        let onward = (&stages[index + 1..], &recorded);
        follow(program, (stage.snapshot, stage.at), &rest, onward)?;
    }
    // One bit of the first later start.
    let [stage, ..] = &stages;
    let at = stage.at + HEADER_BYTES + ORIGIN_AT;
    toggle(&mut log.bytes, at);
    let run = replay_from(program, first, log, recorded.log.bytes)?;
    digest(program, run.world)?.ok_or(Failure::Child)?;
    let stopped = end(program, run, recorded.log.bytes)?.log;
    if (stopped.record, stopped.check) != (stage.record.into(), check::KIND) {
        return Err(Stop::Found(Report::Misled));
    }
    toggle(&mut log.bytes, at);
    for stage in &stages {
        program.handle(Opcode::Close, stage.snapshot)?;
    }
    Ok(())
}

// A replay from `snapshot` over what the log holds from `skipped` on, which must pass every stage in
// the state it was recorded in and then end as the recording did.
fn follow(
    program: &mut BootProgram,
    (snapshot, skipped): (u64, usize),
    log: &Log,
    (stages, recorded): (&[Stage], &Ended),
) -> Result<(), Stop> {
    let length = recorded.log.bytes - skipped as u64;
    let lost = Stop::Found(Report::Lost((STOPS - stages.len()) as u32));
    let run = replay_from(program, snapshot, log, length)?;
    for stage in stages {
        if digest(program, run.world)? != Some(stage.digest) {
            return Err(lost);
        }
    }
    let ended = end(program, run, length)?;
    let agrees = ended.log.check == 0
        && (ended.log.bytes, ended.log.record) == (length, recorded.log.record)
        && ended.ending == recorded.ending;
    if agrees { Ok(()) } else { Err(lost) }
}

fn copy(from: &SharedMemory, range: Range<usize>, to: &mut SharedMemory) {
    let mut chunk = [0; CHUNK];
    for start in range.clone().step_by(CHUNK) {
        let chunk = &mut chunk[..(range.end - start).min(CHUNK)];
        from.read(start, chunk);
        to.write(start - range.start, chunk);
    }
}
