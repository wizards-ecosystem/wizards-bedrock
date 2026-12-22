use native_abi::Call;
use native_abi::ring::{Completion, Opcode, Submission, status};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Failure, Session};

// Each process of a machine with paired roots needs two sets of tables.
pub(super) const FROZEN_FRAMES: u32 = 1024;
// Long enough for a replay to read a whole log before it parks.
const PARK_NS: u64 = 10_000_000_000;
const DIGEST_BYTES: usize = 32;

pub(super) fn freeze(program: &mut BootProgram, world: u64, processes: u64) -> Result<(), Failure> {
    let start = witness_rt::call(Call::Uptime, 0);
    loop {
        match program.handle(Opcode::WorldFreeze, world) {
            Err(Failure::Refused(_, status::BUSY))
                if witness_rt::call(Call::Uptime, 0).saturating_sub(start) < PARK_NS => {}
            Err(error) => return Err(error),
            Ok(done) if done.value == processes => return Ok(()),
            Ok(_) => return Err(Failure::Child),
        }
    }
}

// Ready to be captured, and then the end of the channel that a recorded clone was given.
pub(super) fn begin(entry: &Entry) -> Result<(Session, Data, u64), Failure> {
    let session = Session::open(entry)?;
    let data = Data::take(entry).ok_or(Failure::Entry)?;
    let bootstrap = entry.bootstrap_handle();
    if witness_rt::checkpoint() == 0 {
        return Err(Failure::Child);
    }
    let link = bootstrap ^ session.rekey_delta();
    Ok((session, data, link))
}

// Where a log ended: the kernel's position, the last record's number and why a replay stopped.
pub(super) struct Finish {
    pub(super) bytes: u64,
    pub(super) record: u64,
    pub(super) check: u64,
}

// Follows a log to its end with the caller's position held at `position`.
pub(super) fn finish(session: &mut Session, log: u64, position: u64) -> Result<Finish, Failure> {
    let mut bytes = 0;
    loop {
        let answer = answered(
            session,
            Submission {
                second: bytes,
                ..Submission::about(Opcode::LogAdvance, 0, log, position)
            },
        )?;
        match answer.status {
            status::OK if answer.value > bytes => bytes = answer.value,
            status::DEAD => {
                return Ok(Finish {
                    bytes,
                    record: answer.value,
                    check: answer.extra,
                });
            }
            _ => return Err(Failure::Child),
        }
    }
}

// The digest of a world at its checkpoint, which it then leaves; `None` once the world is ending.
pub(super) fn digest(
    program: &mut BootProgram,
    world: u64,
) -> Result<Option<[u8; DIGEST_BYTES]>, Failure> {
    let digest = parked_digest(program, world)?;
    if digest.is_some() {
        program.handle(Opcode::WorldResume, world)?;
    }
    Ok(digest)
}

pub(super) fn parked_digest(
    program: &mut BootProgram,
    world: u64,
) -> Result<Option<[u8; DIGEST_BYTES]>, Failure> {
    let Some(snapshot) = capture(program, world)? else {
        return Ok(None);
    };
    let digest = digest_of(program, snapshot)?;
    program.handle(Opcode::Close, snapshot)?;
    Ok(Some(digest))
}

// A snapshot of a world at its checkpoint, where it stays; `None` once the world is ending.
pub(super) fn capture(program: &mut BootProgram, world: u64) -> Result<Option<u64>, Failure> {
    match freeze(program, world, 1) {
        Ok(()) => Ok(Some(program.handle(Opcode::WorldSnapshot, world)?.value)),
        Err(Failure::Refused(_, status::DEAD)) => Ok(None),
        Err(failure) => Err(failure),
    }
}

pub(super) fn digest_of(
    program: &mut BootProgram,
    snapshot: u64,
) -> Result<[u8; DIGEST_BYTES], Failure> {
    let written = program.session.submit(
        Submission::about(Opcode::WorldDigest, 0, snapshot, 0).bytes(0, 0, DIGEST_BYTES as u32),
    )?;
    if written.value != DIGEST_BYTES as u64 {
        return Err(Failure::Child);
    }
    let mut digest = [0; DIGEST_BYTES];
    program.data.read(0, &mut digest);
    Ok(digest)
}

// A refusal with the words it came with, which `Session::submit` leaves out.
pub(super) fn answered(
    session: &mut Session,
    submission: Submission,
) -> Result<Completion, Failure> {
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
