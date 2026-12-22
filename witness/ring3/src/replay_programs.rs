use native_abi::message::{BYTE_CAPACITY, BYTES, BYTES_AT};
use native_abi::ring::{Completion, Opcode, Submission, flags, status};
use native_abi::witness::{self, replayed};
use native_abi::{Call, PAGE_BYTES, timepage};
use witness_rt::{Data, Entry};

use crate::boot_program::{Failure, Session};
use crate::describe;
use crate::recording::begin;

const ROUND_NS: u64 = 2_000_000;
const DRAW_BYTES: usize = 32;
const RESERVED_PAGES: u64 = 2;

// Everything the kernel told the program so far, in order.
struct Heard(u64);

impl Heard {
    fn word(&mut self, value: u64) {
        self.0 = (self.0 ^ value)
            .wrapping_mul(0x9e37_79b9_7f4a_7c15)
            .rotate_left(29);
    }

    fn bytes(&mut self, bytes: &[u8]) {
        for word in bytes.as_chunks::<8>().0 {
            self.word(u64::from_le_bytes(*word));
        }
    }
}

// Every round races a message against a timer, so the order of the two answers, the times and the
// draws differ from one recording to the next, and all of them end in memory and in the status.
pub(super) fn steady(entry: &Entry) -> Result<u64, Failure> {
    let (mut session, mut data, link) = begin(entry)?;
    let now = || witness_rt::time_word(entry, timepage::NOW_NS);
    let mut heard = Heard(0);
    heard.word(
        session
            .submit(Submission::simple(Opcode::Echo, 0, replayed::ECHOED))?
            .value,
    );
    for _ in 0..replayed::ROUNDS {
        describe(&mut data, BYTE_CAPACITY, replayed::MESSAGE_BYTES);
        let first = session.publish(&[
            Submission::about(Opcode::ChannelRead, 0, link, 0),
            Submission::simple(Opcode::Timer, 0, ROUND_NS),
        ])?;
        session.enter_and_wait(first);
        let mut answers = [Completion {
            token: 0,
            status: 0,
            value: 0,
            extra: 0,
        }; 2];
        session.collect(first, &mut answers)?;
        for answer in answers {
            if answer.status != status::OK {
                return Err(Failure::Child);
            }
            heard.word(answer.token.into());
            heard.word(answer.value);
        }
        let mut message = [0; replayed::MESSAGE_BYTES];
        data.read(BYTES_AT, &mut message);
        heard.bytes(&message);
        heard.word(now());
        heard.bytes(&draw(&mut session, &data)?);
    }
    place(&mut session, &mut heard, 1)?;
    if witness_rt::checkpoint() != 0 {
        return Err(Failure::Child);
    }
    heard.word(now());
    heard.bytes(&draw(&mut session, &data)?);
    Ok(replayed::Report::Steady(heard.0).encode())
}

const WANDERED_PAGES: u32 = 64;

// Goes on past two checkpoints. What it reserves, maps, opens and hears after each depends on the
// state of its world that no snapshot of its memory shows.
pub(super) fn wander(entry: &Entry) -> Result<u64, Failure> {
    let (mut session, mut data, link) = begin(entry)?;
    let now = || witness_rt::time_word(entry, timepage::NOW_NS);
    let mut heard = Heard(0);
    heard.bytes(&draw(&mut session, &data)?);
    let mut kept = place(&mut session, &mut heard, WANDERED_PAGES)?;
    for _ in 0..replayed::STOPS {
        if witness_rt::checkpoint() != 0 {
            return Err(Failure::Child);
        }
        heard.word(now());
        describe(&mut data, BYTE_CAPACITY, replayed::MESSAGE_BYTES);
        session.simple(Opcode::ChannelRead, link)?;
        let mut message = [0; replayed::MESSAGE_BYTES];
        data.read(BYTES_AT, &mut message);
        heard.bytes(&message);
        let next = place(&mut session, &mut heard, 1)?;
        session.simple(Opcode::Close, kept)?;
        kept = place(&mut session, &mut heard, 1)?;
        session.simple(Opcode::Close, next)?;
        heard.word(kept);
        heard.bytes(&draw(&mut session, &data)?);
    }
    Ok(replayed::Report::Wandered(heard.0).encode())
}

// Maps pages at an address the kernel draws, fills them from all that was heard and returns them.
fn place(session: &mut Session, heard: &mut Heard, pages: u32) -> Result<u64, Failure> {
    let reserved = session
        .submit(Submission::simple(Opcode::Reserve, 0, RESERVED_PAGES))?
        .value;
    let kept = reserved + RESERVED_PAGES * PAGE_BYTES as u64;
    let memory = session.memory(pages)?;
    session.map(0, memory, kept, pages, flags::MAP_WRITE)?;
    heard.word(kept);
    heard.word(memory);
    for page in 0..u64::from(pages) {
        let mut mapped = Data::mapped(kept + page * PAGE_BYTES as u64);
        for at in (0..PAGE_BYTES).step_by(8) {
            heard.word(at as u64);
            mapped.write(at, &heard.0.to_le_bytes());
        }
    }
    Ok(memory)
}

const LONG_DRAWS: usize = 4;
const LONG_DRAW_BYTES: usize = 3072;

// Draws many bytes and then calls its peer, again and again, so that its log soon passes the end of
// its memory while it waits for each answer.
pub(super) fn ask(entry: &Entry) -> Result<u64, Failure> {
    let (mut session, mut data, link) = begin(entry)?;
    let mut heard = Heard(0);
    for _ in 0..replayed::CALLS {
        for _ in 0..LONG_DRAWS {
            session.submit(Submission::simple(Opcode::Random, 0, 0).bytes(
                0,
                0,
                LONG_DRAW_BYTES as u32,
            ))?;
            let mut drawn = [0; 512];
            for at in (0..LONG_DRAW_BYTES).step_by(drawn.len()) {
                data.read(at, &mut drawn);
                heard.bytes(&drawn);
            }
        }
        let mut word = [0; replayed::MESSAGE_BYTES];
        describe(&mut data, BYTES, word.len());
        data.write(BYTE_CAPACITY, &(word.len() as u32).to_le_bytes());
        data.write(BYTES_AT, &heard.0.to_le_bytes());
        let answered = witness_rt::call_with(Call::Call, [link, 0, 0, u64::MAX, 0]);
        if answered != u64::from(status::OK) {
            return Err(Failure::Child);
        }
        data.read(BYTES_AT, &mut word);
        heard.bytes(&word);
        heard.word(witness_rt::time_word(entry, timepage::NOW_NS));
    }
    if witness_rt::checkpoint() != 0 {
        return Err(Failure::Child);
    }
    Ok(replayed::Report::Called(heard.0).encode())
}

// Stops at a checkpoint on a stack that no thread may start on, so its world cannot be captured there.
pub(super) fn stray(entry: &Entry) -> Result<u64, Failure> {
    begin(entry)?;
    witness_rt::enter_with_noncanonical_stack(Call::Checkpoint)
}

const SLOT_BYTES: usize = 64;
const LONGEST: usize = 32;
const GUARD: u8 = 0xA5;

// Copies a drawn number of bytes to a drawn place in a slot and never checks that they fit, so about
// one run in four writes past the slot. The check after it finds that and fails the run.
pub(super) fn flaky(entry: &Entry) -> Result<u64, Failure> {
    let (mut session, data, _) = begin(entry)?;
    let drawn = draw(&mut session, &data)?;
    let start = usize::from(drawn[0]) % SLOT_BYTES;
    let length = usize::from(drawn[1]) % LONGEST;
    let mut memory = [GUARD; SLOT_BYTES + LONGEST];
    memory[start..start + length].copy_from_slice(&drawn[..length]);
    if memory[SLOT_BYTES..].iter().all(|&byte| byte == GUARD) {
        return Ok(witness::AGREED);
    }
    let mut detail = [0; 8];
    detail.copy_from_slice(&drawn[..8]);
    Ok(replayed::Report::Failing(u64::from_le_bytes(detail)).encode())
}

fn draw(session: &mut Session, data: &Data) -> Result<[u8; DRAW_BYTES], Failure> {
    session.submit(Submission::simple(Opcode::Random, 0, 0).bytes(0, 0, DRAW_BYTES as u32))?;
    let mut drawn = [0; DRAW_BYTES];
    data.read(0, &mut drawn);
    Ok(drawn)
}
