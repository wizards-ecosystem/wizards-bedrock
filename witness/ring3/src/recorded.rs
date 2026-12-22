use core::num::NonZeroU64;

use native_abi::limits::MESSAGE_BYTES;
use native_abi::message::BYTES;
use native_abi::replay::{Event, HEADER_BYTES, INBOUND_HEADER, LOG_BYTES, Record, Start};
use native_abi::ring::{self, COMPLETION_BYTES, Opcode, Submission, flags, status};
use native_abi::witness;
use native_abi::witness::behaviour::{CONVERSING, RECORDED};
use native_abi::{Call, PAGE_BYTES, Rights, entry, timepage, wait};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::packet::{read_packet, send_packet};
use crate::recording::{FROZEN_FRAMES, digest, finish, freeze};
use crate::supervisor::{retire_world, with_world};

const LOG_PAGES: u32 = LOG_BYTES.div_ceil(PAGE_BYTES) as u32;
const LOG_BASE: u64 = 0x4800_0000;
const GREETING: u64 = 0x5EED_4C4F_4700;
const DRAW_BYTES: usize = 32;
const TIMER_NS: u64 = 2_000_000;
const LONGEST: usize = HEADER_BYTES + COMPLETION_BYTES + INBOUND_HEADER + MESSAGE_BYTES as usize;

// The last round the first run answers before it is killed, and the last of the conversation.
const LOST_AFTER: u64 = 2;
const ROUNDS: u64 = 4;
// Room for the whole conversation, so its log never wraps and nothing needs to be given back.
const SPARE_PAGES: u32 = 4;
const ANSWER_BYTES: usize = 16;
// Far beyond the run, so it is still pending when the program exits.
const PENDING_NS: u64 = 3_600_000_000_000;

pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    parked(program, RECORDED, record_and_replay)?;
    parked(program, CONVERSING, lose_and_take_over)
}

fn parked(
    program: &mut BootProgram,
    argument: u64,
    check: fn(&mut BootProgram, u64) -> Result<(), Failure>,
) -> Result<(), Failure> {
    with_world(program, FROZEN_FRAMES, |program, world| {
        let parked = program.spawn(Child {
            world,
            argument,
            stack_pages: STACK_PAGES,
            grants: None,
        })?;
        freeze(program, world, 1)?;
        let snapshot = program.handle(Opcode::WorldSnapshot, world)?.value;
        let checked = check(program, snapshot);
        program.handle(Opcode::Close, snapshot)?;
        program.handle(Opcode::Close, parked)?;
        checked
    })
}

// The world is killed in the middle of a conversation. A replay of what its log held after the last
// answer goes on with a new peer, which asks the next question and never repeats one. The one log of
// both runs then replays as if there had been one world.
fn lose_and_take_over(program: &mut BootProgram, snapshot: u64) -> Result<(), Failure> {
    let memory = program.session.memory(LOG_PAGES + SPARE_PAGES)?;
    program.session.map(0, memory, LOG_BASE, LOG_PAGES, 0)?;
    let old = program.handle(Opcode::ChannelCreate, 0)?;
    let lost = program.session.submit(Submission {
        second: old.extra,
        ..Submission::about(Opcode::WorldRecord, 0, snapshot, memory)
    })?;
    for round in 1..=LOST_AFTER {
        handoff::send(
            &mut program.session,
            &mut program.data,
            old.value,
            round,
            &[],
        )?;
        if read_answer(program, old.value)? != answer_to(round) {
            return Err(Failure::Child);
        }
    }
    let handed = advance(&mut program.session, lost.extra, 0, 0)?;
    retire_world(program, lost.value)?;
    program.handle(Opcode::Close, lost.extra)?;
    program.handle(Opcode::Close, old.value)?;

    let new = program.handle(Opcode::ChannelCreate, 0)?;
    let run = start_replay(program, snapshot, memory)?;
    advance(&mut program.session, run.log, handed, 0)?;
    let take_over = Submission {
        second: new.extra,
        ..Submission::about(Opcode::LogTakeOver, 0, run.log, 0)
    };
    if program.session.submit(take_over)?.value != handed
        || !matches!(
            program.session.submit(take_over),
            Err(Failure::Refused(Opcode::LogTakeOver, status::BUSY))
        )
    {
        return Err(Failure::Child);
    }
    for round in LOST_AFTER + 1..=ROUNDS {
        handoff::send(
            &mut program.session,
            &mut program.data,
            new.value,
            round,
            &[],
        )?;
        let mut answer = read_answer(program, new.value)?;
        // The log may end before it says that the last answer was sent, which then comes again.
        if round == LOST_AFTER + 1 && answer == answer_to(LOST_AFTER) {
            answer = read_answer(program, new.value)?;
        }
        if answer != answer_to(round) {
            return Err(Failure::Child);
        }
    }
    let left = digest(program, run.world)?.ok_or(Failure::Child)?;
    let joined = finish(&mut program.session, run.log, handed)?;
    if program.wait(run.process)? != (wait::EXITED, witness::AGREED)
        || joined.check != 0
        || joined.bytes <= handed
    {
        return Err(Failure::Child);
    }
    retire_world(program, run.world)?;
    program.handle(Opcode::Close, run.log)?;
    program.handle(Opcode::Close, new.value)?;

    let mut before = [0; HEADER_BYTES + COMPLETION_BYTES];
    copy_out(joined.bytes, &mut before);
    let peer = program.handle(Opcode::ChannelCreate, 0)?;
    let run = start_replay(program, snapshot, memory)?;
    advance(&mut program.session, run.log, joined.bytes, 0)?;
    // The world cannot pass its last checkpoint yet, so its log is taken over before it ends.
    let end = program.session.submit(Submission {
        second: peer.extra,
        ..Submission::about(Opcode::LogTakeOver, 0, run.log, 0)
    })?;
    if end.value != joined.bytes || digest(program, run.world)? != Some(left) {
        return Err(Failure::Child);
    }
    let again = finish(&mut program.session, run.log, joined.bytes)?;
    if program.wait(run.process)? != (wait::EXITED, witness::AGREED)
        || (again.record, again.check, again.bytes) != (joined.record, 0, joined.bytes)
    {
        return Err(Failure::Child);
    }
    retire_world(program, run.world)?;
    // Its pending timer was cancelled after its `End`, which nothing may follow.
    let mut after = [0; HEADER_BYTES + COMPLETION_BYTES];
    copy_out(joined.bytes, &mut after);
    if after != before {
        return Err(Failure::Child);
    }
    unmap_log(program)?;
    for handle in [run.log, peer.value, memory] {
        program.handle(Opcode::Close, handle)?;
    }
    Ok(())
}

struct Run {
    world: u64,
    log: u64,
    process: u64,
}

fn start_replay(program: &mut BootProgram, snapshot: u64, memory: u64) -> Result<Run, Failure> {
    let started = program.session.submit(Submission {
        flags: flags::REPLAY,
        ..Submission::about(Opcode::WorldRecord, 0, snapshot, memory)
    })?;
    Ok(Run {
        world: started.value,
        log: started.extra,
        process: program.handle(Opcode::WorldProcess, started.value)?.value,
    })
}

fn unmap_log(program: &mut BootProgram) -> Result<(), Failure> {
    program.session.submit(Submission {
        argument: LOG_BASE,
        length: LOG_PAGES,
        ..Submission::simple(Opcode::Unmap, 0, 0)
    })?;
    Ok(())
}

fn read_answer(program: &mut BootProgram, from: u64) -> Result<[u8; ANSWER_BYTES], Failure> {
    let (answer, []) = read_packet(&mut program.session, &mut program.data, from)?;
    Ok(answer)
}

// The round and the sum of every round so far, which a lost or repeated question changes.
fn answer_to(round: u64) -> [u8; ANSWER_BYTES] {
    (u128::from(round) | u128::from(round * (round + 1) / 2) << 64).to_le_bytes()
}

pub(super) fn converse(entry: &Entry) -> Result<(), Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let bootstrap = entry.bootstrap_handle();
    if witness_rt::checkpoint() == 0 {
        return Err(Failure::Child);
    }
    let link = bootstrap ^ session.rekey_delta();
    let mut sum = 0u64;
    loop {
        let (round, []) = handoff::read(&mut session, &mut data, link)?;
        sum += round;
        let answer = (u128::from(round) | u128::from(sum) << 64).to_le_bytes();
        send_packet(&mut session, &mut data, link, &answer, &[])?;
        if round == ROUNDS {
            break;
        }
    }
    witness_rt::checkpoint();
    session.publish(&[Submission::simple(Opcode::Timer, 0, PENDING_NS)])?;
    witness_rt::call(Call::RingEnter, 0);
    Ok(())
}

fn record_and_replay(program: &mut BootProgram, snapshot: u64) -> Result<(), Failure> {
    let memory = program.session.memory(LOG_PAGES)?;
    program.session.map(0, memory, LOG_BASE, LOG_PAGES, 0)?;
    let recorded = record(program, snapshot, memory)?;
    replay(program, snapshot, memory, &recorded)?;
    unmap_log(program)?;
    program.handle(Opcode::Close, memory)?;
    Ok(())
}

// The whole log at once, which fits its memory without wrapping: the clone must end as the recorded
// one did, and agree with every record.
fn replay(
    program: &mut BootProgram,
    snapshot: u64,
    memory: u64,
    recorded: &Seen,
) -> Result<(), Failure> {
    let Run {
        world,
        log,
        process,
    } = start_replay(program, snapshot, memory)?;
    let log_end = finish(&mut program.session, log, recorded.bytes)?;
    let ended = program.wait(process)?;
    if (log_end.record, log_end.check) != (recorded.records, 0)
        || log_end.bytes != recorded.bytes
        || recorded.ending != Some(ended)
    {
        return Err(Failure::Child);
    }
    retire_world(program, world)?;
    program.handle(Opcode::Close, log)?;
    Ok(())
}

fn record(program: &mut BootProgram, snapshot: u64, memory: u64) -> Result<Seen, Failure> {
    let link = program.handle(Opcode::ChannelCreate, 0)?;
    let started = program.session.submit(Submission {
        second: link.extra,
        ..Submission::about(Opcode::WorldRecord, 0, snapshot, memory)
    })?;
    let (world, log) = (started.value, started.extra);
    if !matches!(
        advance(&mut program.session, log, u64::MAX, 0),
        Err(Failure::Refused(Opcode::LogAdvance, status::DENIED))
    ) {
        return Err(Failure::Child);
    }
    // Until it is greeted the world waits, so its end of the channel is open.
    let event = program.handle(Opcode::EventOpen, 0)?.value;
    if !matches!(
        handoff::send(
            &mut program.session,
            &mut program.data,
            link.value,
            GREETING,
            &[(event, Rights::WRITE)],
        ),
        Err(Failure::Refused(Opcode::ChannelWrite, status::DENIED))
    ) {
        return Err(Failure::Child);
    }
    program.handle(Opcode::Close, event)?;
    let process = program.handle(Opcode::WorldProcess, world)?.value;
    handoff::send(
        &mut program.session,
        &mut program.data,
        link.value,
        GREETING,
        &[],
    )?;
    let mut seen = Seen::default();
    follow(&mut program.session, log, &mut seen)?;
    let ended = program.wait(process)?;
    let (sent, []) =
        read_packet::<DRAW_BYTES, 0>(&mut program.session, &mut program.data, link.value)?;
    if ended != (wait::EXITED, witness::AGREED)
        || seen.ending != Some(ended)
        || !seen.greeted
        || !seen.returned
        || seen.draw != Some(sent)
    {
        return Err(Failure::Child);
    }
    retire_world(program, world)?;
    program.handle(Opcode::Close, log)?;
    program.handle(Opcode::Close, link.value)?;
    Ok(seen)
}

fn advance(session: &mut Session, log: u64, position: u64, after: u64) -> Result<u64, Failure> {
    Ok(session
        .submit(Submission {
            second: after,
            ..Submission::about(Opcode::LogAdvance, 0, log, position)
        })?
        .value)
}

// Reads whole records as they appear and gives their room back, until the log ends.
fn follow(session: &mut Session, log: u64, seen: &mut Seen) -> Result<(), Failure> {
    let mut position = 0;
    loop {
        let end = match advance(session, log, position, position) {
            Ok(end) if end > position => end,
            Err(Failure::Refused(Opcode::LogAdvance, status::DEAD)) => return Ok(()),
            Ok(_) => return Err(Failure::Child),
            Err(failure) => return Err(failure),
        };
        while position < end {
            let mut bytes = [0; LONGEST];
            let length = usize::try_from(end - position).map_or(LONGEST, |left| left.min(LONGEST));
            let bytes = &mut bytes[..length];
            copy_out(position, bytes);
            let mut stream = &*bytes;
            while let Ok((record, rest)) = Record::prefix(stream) {
                seen.take(record)?;
                stream = rest;
            }
            let read = length - stream.len();
            if read == 0 {
                return Err(Failure::Child);
            }
            position += read as u64;
        }
        seen.bytes = position;
    }
}

fn copy_out(position: u64, into: &mut [u8]) {
    let mut done = 0;
    while done < into.len() {
        let at = (position + done as u64) % (u64::from(LOG_PAGES) * PAGE_BYTES as u64);
        let offset = at as usize % PAGE_BYTES;
        let count = (into.len() - done).min(PAGE_BYTES - offset);
        Data::mapped(LOG_BASE + at - offset as u64).read(offset, &mut into[done..done + count]);
        done += count;
    }
}

#[derive(Default)]
struct Seen {
    records: u64,
    bytes: u64,
    time: Option<u64>,
    draw: Option<[u8; DRAW_BYTES]>,
    greeted: bool,
    returned: bool,
    ending: Option<(u64, u64)>,
}

impl Seen {
    fn take(&mut self, record: Record<'_>) -> Result<(), Failure> {
        self.records += 1;
        let event = Event::decode(record).ok_or(Failure::Child)?;
        if record.sequence.get() != self.records
            || self.ending.is_some()
            || (self.records == 1) != matches!(event, Event::Start(_))
        {
            return Err(Failure::Child);
        }
        match event {
            Event::Start(start) => {
                if !is_ours(&start) {
                    return Err(Failure::Child);
                }
                self.time = Some(start.origin_ns);
            }
            Event::Time(now) => {
                if self.time.is_none_or(|before| now < before) {
                    return Err(Failure::Child);
                }
                self.time = Some(now);
            }
            Event::Completion { entry, inbound, .. } => {
                if let Some((header, message)) = inbound.split_at_checked(INBOUND_HEADER)
                    && !message.is_empty()
                {
                    self.greeted |= entry.value == message.len() as u64
                        && header[BYTES..][..4] == (message.len() as u32).to_le_bytes()
                        && message == GREETING.to_le_bytes();
                }
            }
            Event::Return { call, .. } => self.returned |= call == Call::RingEnter,
            Event::Pending => {}
            Event::Reply(_) => return Err(Failure::Child),
            Event::Random(bytes) => {
                self.draw = Some(bytes.try_into().map_err(|_| Failure::Child)?);
            }
            Event::End { kind, detail } => self.ending = Some((kind, detail)),
        }
        Ok(())
    }
}

fn is_ours(start: &Start) -> bool {
    start.ring == ring::VERSION
        && u64::from(start.entry) == entry::VERSION
        && start.time_page == timepage::VERSION
        && NonZeroU64::MIN <= start.identity
        && start.key != [0; 32]
}

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let bootstrap = entry.bootstrap_handle();
    if witness_rt::checkpoint() == 0 {
        return Err(Failure::Child);
    }
    let link = bootstrap ^ session.rekey_delta();
    let now = || witness_rt::time_word(entry, timepage::NOW_NS);
    if witness_rt::time_word(entry, timepage::constants::MODE) as u32 != timepage::mode::RECORDED
        || witness_rt::call(Call::Uptime, 0) != now()
        || witness_rt::call(Call::EventRaise, 0) != (-i64::from(status::DENIED)) as u64
        || !matches!(
            session.simple(Opcode::EventOpen, 0),
            Err(Failure::Refused(Opcode::EventOpen, status::DENIED))
        )
    {
        return Err(Failure::Child);
    }
    let due = session
        .submit(Submission::simple(Opcode::Timer, 0, TIMER_NS))?
        .value;
    if now() < due {
        return Err(Failure::Child);
    }
    handoff::receive::<0>(&mut session, &mut data, link, GREETING)?;
    session.submit(Submission {
        length: DRAW_BYTES as u32,
        ..Submission::simple(Opcode::Random, 0, 0)
    })?;
    let mut draw = [0; DRAW_BYTES];
    data.read(0, &mut draw);
    send_packet(&mut session, &mut data, link, &draw, &[])
}
