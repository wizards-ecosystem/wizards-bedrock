use native_abi::replay::{Event, INBOUND_HEADER, RECORD_BYTES, Record};
use native_abi::ring::{Opcode, Submission, status};
use native_abi::witness::durable::{Loss, Report};
use native_abi::{Call, PAGE_BYTES, wait, witness};
use net_core::sequence::SequenceNumber;
use net_core::stack::{FRAME_BYTES, Stack, Storage};
use witness_rt::Entry;

use crate::boot_program::{self, BootGrants, BootProgram, Child, Failure};
use crate::durable_client::{Client, REQUESTS};
use crate::durable_link::{STACK_PAGES, draw, place, put_frame, take_frame, text_end};
use crate::recording::{FROZEN_FRAMES, digest};
use crate::replaying::{self, Log, Run, Shape, end, parked, replay_from, start};
use crate::{GATEWAY, SERVER};

const ROUNDS: u32 = 16;
const MOST_ROUNDS: u32 = 96;
const ROUND_NS: u64 = 30_000_000_000;
const POLL_NS: u64 = 1_000_000;
// The loss comes this many steps or fewer after a request that this many others follow.
const STEPS: u64 = 8;
const _: () = assert!(REQUESTS as u64 > 2 * STEPS, "a loss could miss the stream");
// The buffers of a stack beside what a frozen world needs.
const SERVER_FRAMES: u32 = FROZEN_FRAMES + 2048;
const STREAM_PAGES: u32 = 128;
// A server's frame of this length or less has no byte of an answer.
const EMPTY_FRAME: usize = 60;

type Stop = replaying::Stop<Report>;

// The loader's stack for a supervisor is too small to place a network stack from.
pub(super) fn launch(entry: &Entry) -> Result<u64, Failure> {
    let mut program = BootProgram::open(entry)?;
    let grants = BootGrants {
        image: program.grants.image,
        quota: program.grants.quota,
        ..BootGrants::default()
    };
    let gateway = program.spawn(Child {
        world: 0,
        argument: GATEWAY,
        stack_pages: STACK_PAGES,
        grants: Some(grants),
    })?;
    match program.wait(gateway)? {
        (wait::EXITED, status) => Ok(status),
        _ => Err(Failure::Child),
    }
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut program = BootProgram::open(entry)?;
    let (session, stack, storage) = place(entry)?;
    program.session = session;
    let mut logs = Logs {
        primary: Log::open(&mut program, 0, STREAM_PAGES)?,
        standby: Log::open(&mut program, 1, STREAM_PAGES)?,
    };
    let server = Shape {
        frames: SERVER_FRAMES,
        argument: SERVER,
        stack_pages: STACK_PAGES,
    };
    let mut seen = Seen::default();
    let checked = parked(&mut program, server, |program, snapshot| {
        lose_until_all_seen(program, snapshot, &mut logs, (stack, storage), &mut seen)
    });
    match checked {
        Ok(()) => {}
        Err(Stop::Found(report)) => return Ok(report.encode()),
        Err(Stop::Failed(failure)) => return Err(failure),
    }
    for (loss, rounds) in Loss::ALL.into_iter().zip(seen.losses) {
        tell(&mut program, Report::Lost(loss, rounds))?;
    }
    let [hot, warm] = seen.delays.map(|delay| delay.ns / delay.frames.max(1));
    tell(&mut program, Report::HotDelay(hot))?;
    tell(&mut program, Report::WarmDelay(warm))?;
    Ok(witness::SUPERVISOR_AGREED)
}

// The host reads a report as the exit status of a program that does nothing else.
fn tell(program: &mut BootProgram, report: Report) -> Result<(), Failure> {
    let process = program.spawn(Child {
        world: 0,
        argument: report.encode(),
        stack_pages: boot_program::STACK_PAGES,
        grants: None,
    })?;
    match program.wait(process)? {
        (wait::EXITED, status) if status == report.encode() => Ok(()),
        _ => Err(Failure::Child),
    }
}

struct Logs {
    primary: Log,
    standby: Log,
}

#[derive(Default)]
struct Seen {
    losses: [u64; Loss::ALL.len()],
    // Of the rounds with a standby that followed the log, and of those without.
    delays: [Delay; 2],
}

#[derive(Default)]
struct Delay {
    frames: u64,
    ns: u64,
}

fn lose_until_all_seen(
    program: &mut BootProgram,
    snapshot: u64,
    logs: &mut Logs,
    (stack, storage): (&mut Stack, &mut Storage),
    seen: &mut Seen,
) -> Result<(), Stop> {
    for round in 0..MOST_ROUNDS {
        let now = witness_rt::call(Call::Uptime, 0);
        let client = Client::open(program, stack, storage, round, now)?;
        match lose_once(program, snapshot, logs, client, seen, round) {
            // A world that dies or stops takes its log and its end of the channel with it.
            Err(Stop::Failed(Failure::Refused(_, status::DEAD | status::PEER_CLOSED))) => {
                return Err(Stop::Found(Report::Strayed(round)));
            }
            ended => ended?,
        }
        if round + 1 >= ROUNDS && !seen.losses.contains(&0) {
            return Ok(());
        }
    }
    match Loss::ALL
        .into_iter()
        .zip(seen.losses)
        .find(|pair| pair.1 == 0)
    {
        Some((loss, _)) => Err(Stop::Found(Report::Unseen(loss))),
        None => Ok(()),
    }
}

// One connection from its opening to its end, over the loss of the world that serves it.
fn lose_once(
    program: &mut BootProgram,
    snapshot: u64,
    logs: &mut Logs,
    client: Client<'_>,
    seen: &mut Seen,
    round: u32,
) -> Result<(), Stop> {
    let mut drawn = [0; 8];
    draw(&mut program.session, &program.data, &mut drawn)?;
    let drawn = u64::from_le_bytes(drawn);
    let link = program.handle(Opcode::ChannelCreate, 0)?;
    let serving = start(program, snapshot, &logs.primary, link.extra, 0)?;
    let mut gateway = Gateway {
        program,
        snapshot,
        logs,
        client,
        round,
        link: link.value,
        serving,
        standby: None,
        held: None,
        copied: 0,
        placed: 0,
        logged: 0,
        needed: 0,
        sent_to: None,
        lost_after: 1 + (drawn >> u32::BITS) as u32 % (REQUESTS - STEPS as u32),
        steps: drawn % STEPS,
        lost: None,
        delay: &mut seen.delays[round as usize % 2],
    };
    gateway.follow()?;
    if round.is_multiple_of(2) {
        gateway.standby = Some(gateway.replay_copied()?);
    }
    gateway.carry()?;
    let served = Report::Served(gateway.client.tally.state()).encode();
    let Gateway {
        link,
        serving,
        copied,
        lost,
        ..
    } = gateway;
    seen.losses[lost.ok_or(Failure::Child)? as usize] += 1;

    let Some(left) = digest(program, serving.world)? else {
        return Err(Stop::Found(Report::Strayed(round)));
    };
    let joined = end(program, serving, copied)?;
    program.handle(Opcode::Close, link)?;
    let length = joined.log.bytes;
    if length > u64::from(STREAM_PAGES) * PAGE_BYTES as u64 {
        return Err(Stop::Found(Report::Stalled(round)));
    }
    if joined.log.check != 0 || joined.ending != (wait::EXITED, served) {
        return Err(Stop::Found(Report::WrongAnswer(round)));
    }
    let run = replay_from(program, snapshot, &logs.standby, length)?;
    match digest(program, run.world)? {
        Some(again) if again == left => {}
        Some(_) => return Err(Stop::Found(Report::DigestDiffers(round))),
        None => return Err(Stop::Found(Report::Strayed(round))),
    }
    if !end(program, run, length)?.repeats(&joined) {
        return Err(Stop::Found(Report::Strayed(round)));
    }
    Ok(())
}

struct Gateway<'a> {
    program: &'a mut BootProgram,
    snapshot: u64,
    logs: &'a mut Logs,
    client: Client<'a>,
    round: u32,
    // The gateway's end of the channel to the world that serves now.
    link: u64,
    serving: Run,
    // A replay that follows the copied log.
    standby: Option<Run>,
    // The length of a client's frame that the last world had no room for.
    held: Option<usize>,
    copied: u64,
    // Frames the primary was given, those the copied log holds, and those up to the first that held
    // the last byte sent so far. An acknowledgement or an ARP reply may follow that one.
    placed: u32,
    logged: u32,
    needed: u32,
    sent_to: Option<SequenceNumber>,
    lost_after: u32,
    steps: u64,
    lost: Option<Loss>,
    delay: &'a mut Delay,
}

impl Gateway<'_> {
    // Carries frames both ways until the client has closed. A frame of the primary reaches the
    // client only once the standby's log holds all the primary's log held when it was read.
    fn carry(&mut self) -> Result<(), Stop> {
        let until = witness_rt::call(Call::Uptime, 0).saturating_add(ROUND_NS);
        // Every second pair of rounds reads no answer before the log holds the whole request, so
        // that a loss can fall between the two. The others leave that to the kernel and check it.
        let waits_for_log = self.round & 2 != 0;
        let mut sending = [0; FRAME_BYTES];
        let mut arriving = [0; FRAME_BYTES];
        loop {
            let now = self.now(until)?;
            self.client.step(self.program, now)?;
            loop {
                if self.held.is_none() {
                    self.held = self.client.transmit(now, &mut sending);
                }
                let Some(length) = self.held else { break };
                let BootProgram { session, data, .. } = &mut *self.program;
                if !put_frame(session, data, self.link, &sending[..length])? {
                    break;
                }
                self.held = None;
                self.placed += 1;
                if let Some(end) = text_end(&sending[..length])
                    && self.sent_to.is_none_or(|sent_to| sent_to.is_before(end))
                {
                    self.sent_to = Some(end);
                    self.needed = self.placed;
                }
                self.may_lose(None)?;
            }
            if self.held.is_none() && self.client.is_finished()? {
                return Ok(());
            }
            self.follow()?;
            while waits_for_log && self.lost.is_none() && self.logged < self.placed {
                self.now(until)?;
                self.follow()?;
            }
            self.may_lose(None)?;

            let deadline = now.saturating_add(POLL_NS);
            let data = &mut self.program.data;
            let Some(length) = take_frame(data, self.link, deadline, &mut arriving)? else {
                continue;
            };
            let taken = self.now(until)?;
            self.follow()?;
            if self.may_lose(Some(length))? {
                continue;
            }
            let released = self.now(until)?;
            self.client.receive(released, &arriving[..length]);
            if self.lost.is_none() {
                self.delay.frames += 1;
                self.delay.ns += released - taken;
                if !self.client.is_waiting()? && self.logged < self.needed {
                    return Err(Stop::Found(Report::Uncommitted(self.round)));
                }
                self.may_lose(None)?;
            }
        }
    }

    fn now(&self, until: u64) -> Result<u64, Stop> {
        let now = witness_rt::call(Call::Uptime, 0);
        if now >= until {
            return Err(Stop::Found(Report::Stalled(self.round)));
        }
        Ok(now)
    }

    // Copies what the primary's log gained and hands it to a standby that follows. The root's
    // position stays at the start, so the primary never writes over what is being copied.
    fn follow(&mut self) -> Result<(), Failure> {
        if self.lost.is_some() {
            return Ok(());
        }
        let session = &mut self.program.session;
        let end = session
            .submit(Submission::about(
                Opcode::LogAdvance,
                0,
                self.serving.log,
                0,
            ))?
            .value;
        if end == self.copied {
            return Ok(());
        }
        let mut bytes = [0; RECORD_BYTES];
        while self.copied < end {
            let at = usize::try_from(self.copied).map_err(|_| Failure::Child)?;
            let left = usize::try_from(end - self.copied).unwrap_or(RECORD_BYTES);
            let bytes = &mut bytes[..left.min(RECORD_BYTES)];
            self.logs.primary.bytes.read(at, bytes);
            let (record, rest) = Record::prefix(bytes).map_err(|_| Failure::Child)?;
            let event = Event::decode(record).ok_or(Failure::Child)?;
            if let Event::Return { call, inbound, .. } = event
                && call == Call::Receive
                && inbound.len() > INBOUND_HEADER
            {
                self.logged += 1;
            }
            let length = bytes.len() - rest.len();
            self.logs.standby.bytes.write(at, &bytes[..length]);
            self.copied += length as u64;
        }
        if let Some(standby) = &self.standby {
            let handed = Submission::about(Opcode::LogAdvance, 0, standby.log, self.copied);
            session.submit(handed)?;
        }
        Ok(())
    }

    // One step nearer to the drawn point. There the primary dies before anything is looked at, a
    // frame in the gateway's hand is dropped, and the standby takes over from what was copied.
    fn may_lose(&mut self, in_hand: Option<usize>) -> Result<bool, Stop> {
        if self.lost.is_some() || self.client.asked <= self.lost_after {
            return Ok(false);
        }
        if self.steps > 0 {
            self.steps -= 1;
            return Ok(false);
        }
        self.program.handle(Opcode::WorldKill, self.serving.world)?;
        self.lost = Some(if !self.client.is_waiting()? {
            Loss::Idle
        } else if in_hand.is_some_and(|length| length > EMPTY_FRAME) {
            Loss::Unreleased
        } else if self.held.is_some() || self.logged < self.placed {
            Loss::Unlogged
        } else {
            Loss::Unanswered
        });
        let Run {
            world,
            log,
            process,
        } = self.serving;
        for handle in [world, log, process, self.link] {
            self.program.handle(Opcode::Close, handle)?;
        }
        self.serving = match self.standby.take() {
            Some(standby) => standby,
            None => self.replay_copied()?,
        };
        let link = self.program.handle(Opcode::ChannelCreate, 0)?;
        self.link = link.value;
        let taken = self.program.session.submit(Submission {
            second: link.extra,
            ..Submission::about(Opcode::LogTakeOver, 0, self.serving.log, 0)
        })?;
        if taken.value != self.copied {
            return Err(Stop::Found(Report::Strayed(self.round)));
        }
        Ok(true)
    }

    fn replay_copied(&mut self) -> Result<Run, Failure> {
        replay_from(self.program, self.snapshot, &self.logs.standby, self.copied)
    }
}
