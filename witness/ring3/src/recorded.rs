use core::num::NonZeroU64;

use native_abi::limits::MESSAGE_BYTES;
use native_abi::message::BYTES;
use native_abi::replay::{Event, HEADER_BYTES, INBOUND_HEADER, LOG_BYTES, Record, Start};
use native_abi::ring::{self, COMPLETION_BYTES, Completion, Opcode, Submission, flags, status};
use native_abi::witness::{self, behaviour::RECORDED};
use native_abi::{Call, PAGE_BYTES, Rights, entry, timepage, wait};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::checkpoint::{FROZEN_FRAMES, freeze};
use crate::handoff;
use crate::packet::{read_packet, send_packet};
use crate::supervisor::{retire_world, with_world};

const LOG_PAGES: u32 = LOG_BYTES.div_ceil(PAGE_BYTES) as u32;
const LOG_BASE: u64 = 0x4800_0000;
const GREETING: u64 = 0x5EED_4C4F_4700;
const DRAW_BYTES: usize = 32;
const TIMER_NS: u64 = 2_000_000;
const LONGEST: usize = HEADER_BYTES + COMPLETION_BYTES + INBOUND_HEADER + MESSAGE_BYTES as usize;

pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    with_world(program, FROZEN_FRAMES, |program, world| {
        let parked = program.spawn(Child {
            world,
            argument: RECORDED,
            stack_pages: STACK_PAGES,
            grants: None,
        })?;
        freeze(program, world, 1)?;
        let snapshot = program.handle(Opcode::WorldSnapshot, world)?.value;
        let recorded = record_and_replay(program, snapshot);
        program.handle(Opcode::Close, snapshot)?;
        program.handle(Opcode::Close, parked)?;
        recorded
    })
}

fn record_and_replay(program: &mut BootProgram, snapshot: u64) -> Result<(), Failure> {
    let memory = program.session.memory(LOG_PAGES)?;
    program.session.map(0, memory, LOG_BASE, LOG_PAGES, 0)?;
    let recorded = record(program, snapshot, memory)?;
    replay(program, snapshot, memory, &recorded)?;
    program.session.submit(Submission {
        argument: LOG_BASE,
        length: LOG_PAGES,
        ..Submission::simple(Opcode::Unmap, 0, 0)
    })?;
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
    let started = program.session.submit(Submission {
        flags: flags::REPLAY,
        ..Submission::about(Opcode::WorldRecord, 0, snapshot, memory)
    })?;
    let (world, log) = (started.value, started.extra);
    let process = program.handle(Opcode::WorldProcess, world)?.value;
    let mut after = 0;
    let verdict = loop {
        let answer = answered(
            &mut program.session,
            Submission {
                second: after,
                ..Submission::about(Opcode::LogAdvance, 0, log, recorded.bytes)
            },
        )?;
        match answer.status {
            status::OK if answer.value > after => after = answer.value,
            status::DEAD => break (answer.value, answer.extra),
            _ => return Err(Failure::Child),
        }
    };
    let ended = program.wait(process)?;
    if verdict != (recorded.records, 0) || after != recorded.bytes || recorded.ending != Some(ended)
    {
        return Err(Failure::Child);
    }
    retire_world(program, world)?;
    program.handle(Opcode::Close, log)?;
    Ok(())
}

// A refusal with the words it came with, which `Session::submit` leaves out.
fn answered(session: &mut Session, submission: Submission) -> Result<Completion, Failure> {
    let first = session.publish(&[submission])?;
    session.enter_and_wait(first);
    let mut answers = [Completion {
        token: 0,
        status: 0,
        value: 0,
        extra: 0,
    }];
    session.collect(first, &mut answers)?;
    let [answer] = answers;
    Ok(answer)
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
