use native_abi::message::{BYTES, BYTES_AT};
use native_abi::replay::{Event, HEADER_BYTES, PAIR_BYTES, RECORD_BYTES, Record, check};
use native_abi::ring::{Opcode, Submission};
use native_abi::wait;
use native_abi::witness::behaviour::{FLAKY, STEADY};
use native_abi::witness::replayed::{ECHOED, REPLAYS, ROUNDS, Report};
use native_abi::witness::{self, replayed};
use witness_rt::{Entry, SharedMemory};

use crate::boot_program::{BootProgram, Failure, STACK_PAGES};
use crate::describe;
use crate::recording::{FROZEN_FRAMES, digest, parked_digest};
use crate::replaying::{self, Log, Shape, end, parked, replay_from, start};

// The stream has the pages beyond the kernel's room and never wraps. A recording that outgrew them
// would wait for room and time out at its checkpoint.
const SPARE_PAGES: u32 = 16;
const LONGEST_DELAY_NS: u64 = 4_000_000;
// About one run in four fails, so this many passes in a row mean the program is broken.
const TRIES: u32 = 64;

type Stop = replaying::Stop<Report>;

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut program = BootProgram::open(entry)?;
    let [steady, flaky] = [STEADY, FLAKY].map(|argument| Shape {
        frames: FROZEN_FRAMES,
        argument,
        stack_pages: STACK_PAGES,
    });
    let mut log = Log::open(&mut program, 0, SPARE_PAGES)?;
    let checked = parked(&mut program, steady, |program, snapshot| {
        repeat_digest(program, snapshot, &mut log)
    })
    .and_then(|()| {
        parked(&mut program, flaky, |program, snapshot| {
            repeat_failure(program, snapshot, &log)
        })
    });
    match checked {
        Ok(()) => Ok(witness::SUPERVISOR_AGREED),
        Err(Stop::Found(report)) => Ok(report.encode()),
        Err(Stop::Failed(failure)) => Err(failure),
    }
}

fn repeat_digest(program: &mut BootProgram, snapshot: u64, log: &mut Log) -> Result<(), Stop> {
    let link = program.handle(Opcode::ChannelCreate, 0)?;
    let run = start(program, snapshot, log, link.extra, 0)?;
    for _ in 0..ROUNDS {
        send_late(program, link.value)?;
    }
    let captured = digest(program, run.world)?.ok_or(Failure::Child)?;
    let recorded = end(program, run, 0)?;
    program.handle(Opcode::Close, link.value)?;
    if recorded.log.check != 0
        || recorded.ending.0 != wait::EXITED
        || !matches!(Report::decode(recorded.ending.1), Some(Report::Steady(_)))
    {
        return Err(Failure::Child.into());
    }
    let length = recorded.log.bytes;
    for replay in 0..REPLAYS {
        let run = replay_from(program, snapshot, log, length)?;
        match digest(program, run.world)? {
            Some(again) if again == captured => {}
            Some(_) => return Err(Stop::Found(Report::DigestDiffers(replay))),
            None => return Err(Stop::Found(Report::Strayed(replay))),
        }
        if !end(program, run, length)?.repeats(&recorded) {
            return Err(Stop::Found(Report::Strayed(replay)));
        }
    }
    // The log only supplies a drawn byte, so its replay parks too, with other memory.
    let (at, _) = find(&log.bytes, length, |event| {
        matches!(event, Event::Random(_))
    })?;
    toggle(&mut log.bytes, at + HEADER_BYTES);
    let run = replay_from(program, snapshot, log, length)?;
    if parked_digest(program, run.world)?.is_none_or(|other| other == captured) {
        return Err(Stop::Found(Report::Unseen));
    }
    // Killed where it is parked, since its exit would not be the recorded one.
    program.handle(Opcode::WorldKill, run.world)?;
    end(program, run, length)?;
    toggle(&mut log.bytes, at + HEADER_BYTES);
    for flip in &FLIPS {
        let (at, record) = find(&log.bytes, length, flip.chooses)?;
        let at = at + flip.at;
        toggle(&mut log.bytes, at);
        let run = replay_from(program, snapshot, log, length)?;
        if digest(program, run.world)?.is_some() {
            return Err(Stop::Found(Report::Accepted(record)));
        }
        let stopped = end(program, run, length)?.log;
        if (stopped.record, stopped.check) != (record.into(), flip.check) {
            return Err(Stop::Found(Report::Misplaced(record)));
        }
        toggle(&mut log.bytes, at);
    }
    Ok(())
}

// Records runs until one fails, which its log must then make every replay do.
fn repeat_failure(program: &mut BootProgram, snapshot: u64, log: &Log) -> Result<(), Stop> {
    for _ in 0..TRIES {
        let run = start(program, snapshot, log, 0, 0)?;
        let recorded = end(program, run, 0)?;
        if recorded.log.check != 0 || recorded.ending.0 != wait::EXITED {
            return Err(Failure::Child.into());
        }
        if recorded.ending.1 == witness::AGREED {
            continue;
        }
        if !matches!(Report::decode(recorded.ending.1), Some(Report::Failing(_))) {
            return Err(Failure::Child.into());
        }
        for replay in 0..REPLAYS {
            let run = replay_from(program, snapshot, log, recorded.log.bytes)?;
            if !end(program, run, recorded.log.bytes)?.repeats(&recorded) {
                return Err(Stop::Found(Report::Mended(replay)));
            }
        }
        return Ok(());
    }
    Err(Stop::Found(Report::Unfailing))
}

// Sends drawn bytes after a drawn delay.
fn send_late(program: &mut BootProgram, to: u64) -> Result<(), Failure> {
    let mut message = [0; replayed::MESSAGE_BYTES];
    program
        .session
        .submit(Submission::simple(Opcode::Random, 0, 0).bytes(
            0,
            0,
            replayed::MESSAGE_BYTES as u32,
        ))?;
    program.data.read(0, &mut message);
    let delay = u64::from_le_bytes(message) % LONGEST_DELAY_NS + 1;
    program
        .session
        .submit(Submission::simple(Opcode::Timer, 0, delay))?;
    describe(&mut program.data, BYTES, replayed::MESSAGE_BYTES);
    program.data.write(BYTES_AT, &message);
    program.handle(Opcode::ChannelWrite, to)?;
    Ok(())
}

// One byte of the first record that `chooses` accepts, `at` bytes in, which `check` must find.
struct Flip {
    chooses: fn(&Event<'_>) -> bool,
    at: usize,
    check: u64,
}

const FLIPS: [Flip; 3] = [
    Flip {
        chooses: |event| matches!(event, Event::Completion { entry, .. } if entry.value == ECHOED),
        at: HEADER_BYTES + 8,
        check: check::COMPLETION,
    },
    Flip {
        chooses: |event| matches!(event, Event::Return { .. }),
        at: HEADER_BYTES + PAIR_BYTES / 2,
        check: check::RETURN,
    },
    Flip {
        chooses: |event| matches!(event, Event::Time(_)),
        at: HEADER_BYTES / 2,
        check: check::SEQUENCE,
    },
];

// Where the first record that `chooses` accepts begins, and its number.
fn find(
    log: &SharedMemory,
    length: u64,
    chooses: fn(&Event<'_>) -> bool,
) -> Result<(usize, u32), Failure> {
    let length = usize::try_from(length).map_err(|_| Failure::Child)?;
    let mut bytes = [0; RECORD_BYTES];
    let mut at = 0;
    while at < length {
        let bytes = &mut bytes[..RECORD_BYTES.min(length - at)];
        log.read(at, bytes);
        let (record, rest) = Record::prefix(bytes).map_err(|_| Failure::Child)?;
        let event = Event::decode(record).ok_or(Failure::Child)?;
        if chooses(&event) {
            let record = u32::try_from(record.sequence.get()).map_err(|_| Failure::Child)?;
            return Ok((at, record));
        }
        at += bytes.len() - rest.len();
    }
    Err(Failure::Child)
}

fn toggle(log: &mut SharedMemory, at: usize) {
    let mut byte = [0];
    log.read(at, &mut byte);
    byte[0] ^= 1;
    log.write(at, &byte);
}
