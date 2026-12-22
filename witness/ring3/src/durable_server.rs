use native_abi::timepage;
use native_abi::witness::durable::Report;
use net_core::connection::{End, State};
use net_core::stack::{Connection, FRAME_BYTES, Handle, Stack, Storage};
use witness_rt::Entry;

use crate::boot_program::Failure;
use crate::durable_link::{
    ANSWER_BYTES, LENGTH_BYTES, LONGEST_PAYLOAD, PORT, REQUEST_BYTES, SERVER, Tally, place,
    put_frame, stale, start, take_frame,
};
use crate::recording::begin;

// Serves one connection until its client has finished. It never learns that it is recorded or
// replayed, or that its log is taken over.
pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let (_, mut data, link) = begin(entry)?;
    let (mut session, stack, storage) = place(entry)?;
    start(&mut session, &data, stack, SERVER)?;
    let listener = stack.listen(PORT).map_err(stale)?;
    let now = || witness_rt::time_word(entry, timepage::NOW_NS);
    let mut service = Service {
        tally: Tally::NONE,
        request: [0; REQUEST_BYTES],
        filled: 0,
    };
    let mut accepted = None;
    let mut frame = [0; FRAME_BYTES];
    let end = loop {
        if accepted.is_none() {
            accepted = stack.accept(listener).map_err(stale)?;
        }
        if let Some(connection) = accepted {
            service.answer(now(), stack, storage, connection)?;
            let status = stack.connection(connection).map_err(stale)?.status();
            if status.state == State::Closed {
                break status.end;
            }
        }
        while let Some(length) = stack.transmit(now(), storage, &mut frame) {
            // One that finds no room is lost as on a wire.
            put_frame(&mut session, &mut data, link, &frame[..length])?;
        }
        let deadline = stack.next_deadline().unwrap_or(u64::MAX);
        if let Some(length) = take_frame(&mut data, link, deadline, &mut frame)? {
            stack.receive(now(), &frame[..length], storage);
        }
    };
    if end != Some(End::Finished) || witness_rt::checkpoint() != 0 {
        return Err(Failure::Child);
    }
    Ok(Report::Served(service.tally.state()).encode())
}

struct Service {
    tally: Tally,
    request: [u8; REQUEST_BYTES],
    filled: usize,
}

impl Service {
    fn answer(
        &mut self,
        now: u64,
        stack: &mut Stack,
        storage: &mut Storage,
        connection: Handle<Connection>,
    ) -> Result<(), Failure> {
        loop {
            let wanted = self.wanted()?;
            let into = &mut self.request[self.filled..wanted];
            let count = stack.read(connection, into, storage).map_err(stale)?;
            if count == 0 {
                break;
            }
            self.filled += count;
            if self.filled < self.wanted()? {
                continue;
            }
            self.tally.add(&self.request[..self.filled]);
            self.filled = 0;
            let answer = self.tally.answer();
            let written = stack.write(now, connection, &answer, storage);
            if written.map_err(stale)? != ANSWER_BYTES {
                return Err(Failure::Child);
            }
        }
        let status = stack.connection(connection).map_err(stale)?.status();
        if status.peer_finished {
            stack.shutdown(now, connection).map_err(stale)?;
        }
        Ok(())
    }

    // The bytes of the request in hand, as far as is known. No payload is empty.
    fn wanted(&self) -> Result<usize, Failure> {
        let [low, high, ..] = self.request;
        if self.filled < LENGTH_BYTES {
            return Ok(LENGTH_BYTES);
        }
        match usize::from(u16::from_le_bytes([low, high])) {
            length @ 1..=LONGEST_PAYLOAD => Ok(LENGTH_BYTES + length),
            _ => Err(Failure::Child),
        }
    }
}
