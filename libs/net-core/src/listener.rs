use core::net::SocketAddrV4;

use crate::connection::{Connection, HalfOpen};
use crate::queue::Queue;
use crate::round_trip::SECOND_NS;
use crate::storage::CONNECTIONS;
use crate::table::Handle;
use crate::wire::ethernet::MacAddress;

pub(crate) const HALF_OPEN: usize = 128;
// Half of the table, so that one listener nobody accepts from cannot fill it.
pub const BACKLOG: usize = CONNECTIONS / 2;
// Sent at 0, 1 and 3 seconds, so a record that is never acknowledged lives for 7.
const ANSWERS: u8 = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Pending {
    pub(crate) record: HalfOpen,
    // Answers go back to where the SYN came from, so a forged source starts no address lookup.
    pub(crate) hardware: MacAddress,
    // A count and not a time, because a flood brings many within one clock step.
    arrival: u64,
    answer_at: u64,
    answers: u8,
}

impl Pending {
    pub(crate) const fn new(record: HalfOpen, hardware: MacAddress) -> Self {
        Self {
            record,
            hardware,
            arrival: 0,
            answer_at: record.answered_at,
            answers: 0,
        }
    }
}

// A listening TCP port.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Listener {
    pub(crate) port: u16,
    pub(crate) accepted: Queue<Handle<Connection>, BACKLOG>,
    half_open: [Option<Pending>; HALF_OPEN],
    arrivals: u64,
}

impl Listener {
    pub(crate) const fn new(port: u16) -> Self {
        Self {
            port,
            accepted: Queue::EMPTY,
            half_open: [None; HALF_OPEN],
            arrivals: 0,
        }
    }

    pub(crate) fn find(&self, remote: SocketAddrV4) -> Option<HalfOpen> {
        self.half_open
            .iter()
            .flatten()
            .find(|pending| pending.record.remote == remote)
            .map(|pending| pending.record)
    }

    // With no room the oldest record goes, so a handshake is lost when a table's worth of others
    // begins within its round trip.
    pub(crate) fn admit(&mut self, pending: Pending) {
        self.arrivals += 1;
        let oldest = self
            .half_open
            .iter_mut()
            .min_by_key(|slot| slot.map(|pending| pending.arrival));
        if let Some(slot) = oldest {
            *slot = Some(Pending {
                arrival: self.arrivals,
                ..pending
            });
        }
    }

    pub(crate) fn forget(&mut self, remote: SocketAddrV4) {
        for slot in &mut self.half_open {
            if slot.is_some_and(|pending| pending.record.remote == remote) {
                *slot = None;
            }
        }
    }

    pub(crate) fn answer_again(&mut self, now: u64, remote: SocketAddrV4) {
        for pending in self.half_open.iter_mut().flatten() {
            if pending.record.remote == remote && pending.answers < ANSWERS {
                pending.answer_at = now;
            }
        }
    }

    // The next record whose answer is due, with the answer counted as sent.
    pub(crate) fn next_answer(&mut self, now: u64) -> Option<Pending> {
        for slot in &mut self.half_open {
            let Some(pending) = slot.as_mut().filter(|pending| pending.answer_at <= now) else {
                continue;
            };
            if pending.answers == ANSWERS {
                *slot = None;
                continue;
            }
            pending.answer_at = now.saturating_add(SECOND_NS << pending.answers);
            pending.record.answered_at = now;
            pending.record.retries = pending.answers;
            pending.answers += 1;
            return Some(*pending);
        }
        None
    }

    pub(crate) fn next_deadline(&self) -> Option<u64> {
        self.half_open
            .iter()
            .flatten()
            .map(|pending| pending.answer_at)
            .min()
    }
}
