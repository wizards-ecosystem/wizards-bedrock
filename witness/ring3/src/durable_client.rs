use core::net::SocketAddrV4;

use native_abi::witness::durable::Report;
use net_core::connection::{Policy, State, Status};
use net_core::stack::{Connection, Frame, Handle, Interface, Stack, Storage};
use net_core::wire::ethernet::MacAddress;
use net_core::wire::ipv4::Ipv4Address;

use crate::boot_program::{BootProgram, Failure};
use crate::durable_link::{
    ANSWER_BYTES, LENGTH_BYTES, LONGEST_PAYLOAD, PORT, REQUEST_BYTES, Tally, draw, stale, start,
};
use crate::replaying;

pub(super) const REQUESTS: u32 = 48;
pub(super) const SERVER: Interface = interface(1);
const CLIENT: Interface = interface(2);

type Stop = replaying::Stop<Report>;

const fn interface(host: u8) -> Interface {
    Interface {
        hardware: MacAddress([0x02, 0x42, 0x44, 0x55, 0, host]),
        address: Ipv4Address::new(10, 0, 0, host),
        prefix_length: 24,
        gateway: None,
    }
}

// Sends each request as soon as the last was answered, and checks every byte it gets.
pub(super) struct Client<'a> {
    stack: &'a mut Stack,
    storage: &'a mut Storage,
    connection: Handle<Connection>,
    round: u32,
    pub(super) tally: Tally,
    pub(super) asked: u32,
    is_waiting: bool,
    answer: [u8; ANSWER_BYTES],
    filled: usize,
}

impl<'a> Client<'a> {
    pub(super) fn open(
        program: &mut BootProgram,
        stack: &'a mut Stack,
        storage: &'a mut Storage,
        round: u32,
        now: u64,
    ) -> Result<Self, Failure> {
        start(&mut program.session, &program.data, stack, CLIENT)?;
        let server = SocketAddrV4::new(SERVER.address, PORT);
        let connection = stack.connect(now, server).map_err(stale)?;
        // The last piece of a request does not wait for the pieces before it.
        let policy = Policy {
            nagle: false,
            ..Policy::default()
        };
        stack.set_policy(connection, policy).map_err(stale)?;
        Ok(Self {
            stack,
            storage,
            connection,
            round,
            tally: Tally::NONE,
            asked: 0,
            is_waiting: false,
            answer: [0; ANSWER_BYTES],
            filled: 0,
        })
    }

    fn status(&self) -> Result<Status, Failure> {
        Ok(self
            .stack
            .connection(self.connection)
            .map_err(stale)?
            .status())
    }

    // Whether a request is out whose answer has not come whole.
    pub(super) fn is_waiting(&self) -> Result<bool, Failure> {
        Ok(self.is_waiting && self.filled + self.status()?.readable < ANSWER_BYTES)
    }

    pub(super) fn is_finished(&self) -> Result<bool, Failure> {
        Ok(self.status()?.state == State::TimeWait)
    }

    // Takes what came and asks again if the answer is whole.
    pub(super) fn step(&mut self, program: &mut BootProgram, now: u64) -> Result<(), Stop> {
        if self.status()?.end.is_some() {
            return Err(Stop::Found(Report::Reset(self.round)));
        }
        if self.is_waiting {
            let into = &mut self.answer[self.filled..];
            let read = self.stack.read(self.connection, into, self.storage);
            self.filled += read.map_err(stale)?;
            if self.filled < ANSWER_BYTES {
                return Ok(());
            }
            if self.answer != self.tally.answer() {
                return Err(Stop::Found(Report::WrongAnswer(self.round)));
            }
            self.is_waiting = false;
        }
        if self.status()?.readable != 0 {
            return Err(Stop::Found(Report::WrongAnswer(self.round)));
        }
        if self.asked == REQUESTS {
            let ended = self.stack.shutdown(now, self.connection);
            ended.map_err(stale)?;
            return Ok(());
        }
        Ok(self.ask(program, now)?)
    }

    fn ask(&mut self, program: &mut BootProgram, now: u64) -> Result<(), Failure> {
        let mut request = [0; REQUEST_BYTES];
        draw(&mut program.session, &program.data, &mut request)?;
        let [low, high, ..] = request;
        let length = usize::from(u16::from_le_bytes([low, high])) % LONGEST_PAYLOAD + 1;
        request[..LENGTH_BYTES].copy_from_slice(&(length as u16).to_le_bytes());
        let request = &request[..LENGTH_BYTES + length];
        let written = self
            .stack
            .write(now, self.connection, request, self.storage);
        if written.map_err(stale)? != request.len() {
            return Err(Failure::Child);
        }
        self.tally.add(request);
        self.asked += 1;
        self.is_waiting = true;
        self.filled = 0;
        Ok(())
    }

    pub(super) fn transmit(&mut self, now: u64, frame: &mut Frame) -> Option<usize> {
        self.stack.transmit(now, self.storage, frame)
    }

    pub(super) fn receive(&mut self, now: u64, frame: &[u8]) {
        self.stack.receive(now, frame, self.storage);
    }
}
