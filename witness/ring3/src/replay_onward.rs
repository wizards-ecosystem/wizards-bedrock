use core::num::{NonZeroU32, NonZeroU64};
use core::ops::Range;

use native_abi::replay::{
    Event, HEADER_BYTES, Kind, Record, START_BYTES, Start, TIME_BYTES, check,
};
use native_abi::ring::{Completion, Opcode, Submission, flags, status};
use native_abi::witness::replayed::{Report, STOPS};
use native_abi::{Call, PAGE_BYTES, wait};
use witness_rt::SharedMemory;

use crate::boot_program::{BootProgram, Failure};
use crate::recording::{answered, capture, digest, digest_of, freeze};
use crate::replay_supervisor::{SPARE_PAGES, Stop, find, send_late, toggle};
use crate::replaying::{Ended, Log, end, replay_from, start};

type Digest = [u8; 32];

// Where a start says when its world left the checkpoint.
const ORIGIN_AT: usize = 24;
// Where a stream says how many cache colours its machine has.
const COLOURS_AT: usize = 52;
const CHUNK: usize = 512;
// Streams are mapped above the logs.
const STREAMS: u64 = SharedMemory::WINDOW.start + (1 << 28);
const STREAM_SPAN: u64 = 1 << 26;
// How many times an increment over the checkpoint before must fit in the whole snapshot.
const SMALLER: usize = 4;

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
    let imports = transfer(program, first, &stages)?;
    let resident = stages.map(|stage| stage.snapshot);
    for (snapshot, stage) in resident
        .into_iter()
        .zip(0..)
        .chain(imports.into_iter().zip([0, 1, 1]))
    {
        let at = stages[stage].at;
        copy(&log.bytes, at..length, &mut rest.bytes);
        let onward = (&stages[stage + 1..], &recorded);
        follow(program, (snapshot, at), &rest, onward)?;
        program.handle(Opcode::Close, snapshot)?;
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
    Ok(())
}

// The world parks where no capture is admitted, so its log has no later start. One that is put there,
// and says all else that the world would say, must still stop a replay.
pub(super) fn mislead(program: &mut BootProgram, snapshot: u64, log: &mut Log) -> Result<(), Stop> {
    let run = start(program, snapshot, log, 0, 0)?;
    freeze(program, run.world, 1)?;
    if !matches!(
        program.handle(Opcode::WorldSnapshot, run.world),
        Err(Failure::Refused(Opcode::WorldSnapshot, status::DENIED))
    ) {
        return Err(Failure::Child.into());
    }
    program.handle(Opcode::WorldResume, run.world)?;
    let recorded = end(program, run, 0)?;
    let length = usize::try_from(recorded.log.bytes).map_err(|_| Failure::Child)?;
    let (at, _) = find(&log.bytes, 0..length, |event| {
        matches!(
            event,
            Event::Return {
                call: Call::Checkpoint,
                ..
            }
        )
    })?;
    // The world was served the time of the call and then the time it left at.
    let is_time = |event: &Event<'_>| matches!(event, Event::Time(_));
    let left = at.checked_sub(TIME_BYTES).ok_or(Failure::Child)?;
    let called = left.checked_sub(TIME_BYTES).ok_or(Failure::Child)?;
    let (_, record) = find(&log.bytes, called..left, is_time)?;
    let mut origin = [0; size_of::<u64>()];
    log.bytes.read(called + HEADER_BYTES, &mut origin);

    let mut bytes = [0; START_BYTES];
    log.bytes.read(0, &mut bytes);
    let first = Record::read(&bytes).ok_or(Failure::Child)?;
    let Some(Event::Start(first)) = Event::decode(first) else {
        return Err(Failure::Child.into());
    };
    let payload = Start {
        goes_on: true,
        origin_ns: u64::from_le_bytes(origin),
        ..first
    }
    .encode();
    let sequence = NonZeroU64::from(NonZeroU32::new(record + 1).ok_or(Failure::Child)?);
    // No record follows it, so a replay that believed it stops at the number after its own.
    let mut forged = [0; START_BYTES + HEADER_BYTES];
    Record {
        kind: Kind::Start,
        sequence,
        payload: &payload,
    }
    .write(&mut forged[..START_BYTES])
    .ok_or(Failure::Child)?;
    log.bytes.write(left, &forged);
    let handed = (left + forged.len()) as u64;
    let run = replay_from(program, snapshot, log, handed)?;
    freeze(program, run.world, 1)?;
    program.handle(Opcode::WorldResume, run.world)?;
    let stopped = end(program, run, handed)?.log;
    if (stopped.record, stopped.check) != (sequence.get(), check::KIND) {
        return Err(Stop::Found(Report::Misled));
    }
    Ok(())
}

// What a machine that never ran the world makes of its snapshots: the first whole, and the second
// whole and as an increment over that import.
fn transfer(
    program: &mut BootProgram,
    unrelated: u64,
    [early, late]: &[Stage; STOPS],
) -> Result<[u64; 3], Stop> {
    let whole = Stream::export(program, 0, early.snapshot, 0)?;
    let base = whole.import(program, 0, early.digest)?;
    let whole = Stream::export(program, 1, late.snapshot, 0)?;
    let direct = whole.import(program, 0, late.digest)?;
    let mut increment = Stream::export(program, 2, late.snapshot, early.snapshot)?;
    let joined = increment.import(program, base, late.digest)?;
    if increment.length * SMALLER > whole.length {
        return Err(Stop::Found(Report::Swollen));
    }
    for other in [0, unrelated] {
        if !matches!(
            increment.offer(program, other),
            Err(Failure::Refused(Opcode::WorldImport, status::DENIED))
        ) {
            return Err(Stop::Found(Report::Forged));
        }
    }
    // Half way lies a page's own bytes, which nothing but the digest covers.
    for (at, expected) in [
        (COLOURS_AT, status::UNAVAILABLE),
        (increment.length / 2, status::BAD_BUFFER),
    ] {
        toggle(&mut increment.bytes, at);
        if !matches!(
            increment.offer(program, base),
            Err(Failure::Refused(Opcode::WorldImport, refused)) if refused == expected
        ) {
            return Err(Stop::Found(Report::Forged));
        }
        toggle(&mut increment.bytes, at);
    }
    Ok([base, direct, joined])
}

struct Stream {
    memory: u64,
    bytes: SharedMemory,
    length: usize,
}

impl Stream {
    fn export(
        program: &mut BootProgram,
        index: u64,
        snapshot: u64,
        base: u64,
    ) -> Result<Self, Failure> {
        let into = |memory| Submission {
            second: base,
            ..Submission::about(Opcode::WorldExport, 0, snapshot, memory)
        };
        let small = program.session.memory(1)?;
        let refused = answered(&mut program.session, into(small))?;
        program.handle(Opcode::Close, small)?;
        if refused.status != status::TOO_SMALL {
            return Err(Failure::Refused(Opcode::WorldExport, refused.status));
        }
        let length = usize::try_from(refused.extra).map_err(|_| Failure::Child)?;
        let pages = u32::try_from(length.div_ceil(PAGE_BYTES)).map_err(|_| Failure::Child)?;
        let memory = program.session.memory(pages)?;
        if program.session.submit(into(memory))?.value != refused.extra {
            return Err(Failure::Child);
        }
        let at = STREAMS + index * STREAM_SPAN;
        let bytes = SharedMemory::mapped(at, length).ok_or(Failure::Child)?;
        program
            .session
            .map(0, memory, at, pages, flags::MAP_WRITE)?;
        Ok(Self {
            memory,
            bytes,
            length,
        })
    }

    fn offer(&self, program: &mut BootProgram, base: u64) -> Result<Completion, Failure> {
        let quota = program.grants.quota.ok_or(Failure::Bootstrap)?;
        program.session.submit(Submission {
            second: base,
            offset: self.length as u64,
            ..Submission::about(Opcode::WorldImport, 0, quota, self.memory)
        })
    }

    fn import(&self, program: &mut BootProgram, base: u64, expected: Digest) -> Result<u64, Stop> {
        let made = self.offer(program, base)?;
        if made.extra != 1 || digest_of(program, made.value)? != expected {
            return Err(Stop::Found(Report::Foreign));
        }
        Ok(made.value)
    }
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
