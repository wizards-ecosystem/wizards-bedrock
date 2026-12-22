use native_abi::ring::{Opcode, Submission, status};
use native_abi::{Call, PAGE_BYTES, message, wait};
use net_core::stack::{self, FRAME_BYTES, Frame, Interface, STORAGE_BYTES, Stack, Storage};
use witness_rt::{Data, Entry, Ring};

use crate::boot_program::{BootGrants, BootProgram, Child, Failure, Session};
use crate::packet::{offer_room, send_packet};
use crate::recording::FROZEN_FRAMES;

// A stack passes through the call stack once, on its way to memory of its own.
pub(super) const STACK_PAGES: u32 = 64;
// The buffers of a stack beside what a frozen world needs.
pub(super) const SERVER_FRAMES: u32 = FROZEN_FRAMES + 2048;
pub(super) const PORT: u16 = 7;
// A request is its payload's length, two bytes, and the payload.
pub(super) const LENGTH_BYTES: usize = 2;
pub(super) const LONGEST_PAYLOAD: usize = 3000;
pub(super) const REQUEST_BYTES: usize = LENGTH_BYTES + LONGEST_PAYLOAD;
pub(super) const ANSWER_BYTES: usize = 16;

const STORAGE_AT: u64 = 0x5000_0000;
const STACK_AT: u64 = STORAGE_AT + (STORAGE_BYTES as u64).next_multiple_of(PAGE_BYTES as u64);

// How many requests came and a hash of their bytes in order, so one that is lost, repeated, altered
// or out of turn shows in every later answer.
pub(super) struct Tally {
    requests: u64,
    hash: u64,
}

impl Tally {
    pub(super) const NONE: Self = Self {
        requests: 0,
        hash: 0xcbf2_9ce4_8422_2325,
    };

    pub(super) fn add(&mut self, request: &[u8]) {
        self.requests += 1;
        for &byte in request {
            self.hash = (self.hash ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    pub(super) fn answer(&self) -> [u8; ANSWER_BYTES] {
        (u128::from(self.requests) | u128::from(self.hash) << u64::BITS).to_le_bytes()
    }

    pub(super) fn state(&self) -> u64 {
        self.hash ^ self.requests
    }
}

// The loader's stack for a supervisor is too small to place a network stack from.
pub(super) fn launch(entry: &Entry, argument: u64) -> Result<u64, Failure> {
    let mut program = BootProgram::open(entry)?;
    let grants = BootGrants {
        image: program.grants.image,
        quota: program.grants.quota,
        ..BootGrants::default()
    };
    let child = program.spawn(Child {
        world: 0,
        argument,
        stack_pages: STACK_PAGES,
        grants: Some(grants),
    })?;
    match program.wait(child)? {
        (wait::EXITED, status) => Ok(status),
        _ => Err(Failure::Child),
    }
}

pub(super) type Placed = (Session, &'static mut Stack, &'static mut Storage);

// The stack in memory of its own, and a session to use from then on instead of the one that was
// opened, since a session counts what it has submitted itself.
pub(super) fn place(entry: &Entry) -> Result<Placed, Failure> {
    let mut ring = Ring::mapped(entry.ring());
    let storage = ring.place_zeroed(STORAGE_AT).ok_or(Failure::Child)?;
    let stack = ring.place(STACK_AT, Stack::VACANT).ok_or(Failure::Child)?;
    Ok((Session::over(ring), stack, storage))
}

pub(super) fn start(
    session: &mut Session,
    data: &Data,
    stack: &mut Stack,
    interface: Interface,
) -> Result<(), Failure> {
    let mut key = [0; 16];
    draw(session, data, &mut key)?;
    stack.start(interface, key).map_err(stale)
}

pub(super) fn draw(session: &mut Session, data: &Data, into: &mut [u8]) -> Result<(), Failure> {
    session.submit(Submission::simple(Opcode::Random, 0, 0).bytes(0, 0, into.len() as u32))?;
    data.read(0, into);
    Ok(())
}

pub(super) fn stale(_: stack::Error) -> Failure {
    Failure::Child
}

// Answers whether the peer's queue had room.
pub(super) fn put_frame(
    session: &mut Session,
    data: &mut Data,
    to: u64,
    frame: &[u8],
) -> Result<bool, Failure> {
    match send_packet(session, data, to, frame, &[]) {
        Ok(()) => Ok(true),
        Err(Failure::Refused(Opcode::ChannelWrite, status::FULL)) => Ok(false),
        Err(failure) => Err(failure),
    }
}

// The length of the next frame, or `None` if none came before the deadline.
pub(super) fn take_frame(
    data: &mut Data,
    from: u64,
    deadline: u64,
    frame: &mut Frame,
) -> Result<Option<usize>, Failure> {
    offer_room::<FRAME_BYTES, 0>(data);
    match witness_rt::call_with(Call::Receive, [from, 0, 0, deadline, 0]) as u32 {
        status::OK => {}
        status::TIMED_OUT => return Ok(None),
        code => return Err(Failure::Refused(Opcode::ChannelRead, code)),
    }
    let mut length = [0; 4];
    data.read(message::BYTES, &mut length);
    let length = u32::from_le_bytes(length) as usize;
    let bytes = frame.get_mut(..length).ok_or(Failure::Child)?;
    data.read(message::BYTES_AT, bytes);
    Ok(Some(length))
}
