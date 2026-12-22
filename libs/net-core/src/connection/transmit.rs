use crate::ring;
use crate::sequence::SequenceNumber;
use crate::wire::tcp::{Flags, Header};

use super::{Connection, EXPIRIES_BEFORE_GIVING_UP, End, State, Timed, count, opening_header};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Segment<'a> {
    pub header: Header,
    pub payload: [&'a [u8]; 2],
}

impl Segment<'_> {
    const fn empty(header: Header) -> Self {
        Self {
            header,
            payload: [&[], &[]],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Piece {
    offset: u32,
    length: u32,
    fin: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Action {
    TimeOut,
    Synchronize,
    Send(Piece),
    Acknowledge,
    Expire,
}

impl Connection {
    // The earliest time `transmit` would act. Both ask `next_action`, so neither can differ.
    pub fn next_deadline(&self) -> Option<u64> {
        self.next_action().map(|(at, _)| at)
    }

    // All that is due is the end of TIME-WAIT, which sends nothing.
    pub(crate) fn is_expiring(&self, now: u64) -> bool {
        matches!(self.next_action(), Some((at, Action::Expire)) if at <= now)
    }

    // Call until it answers `None`.
    pub fn transmit<'a>(
        &mut self,
        now: u64,
        send_storage: &'a [u8],
    ) -> Result<Option<Segment<'a>>, ring::Error> {
        if send_storage.len() != self.send_ring.capacity() {
            return Err(ring::Error::Storage);
        }
        self.observe(now);
        let idle = self.clock.saturating_sub(self.last_sent) > self.round_trip.timeout();
        if idle && self.send_highest == self.unacknowledged {
            self.congestion.restart_after_idle();
        }
        let segment = self.act(send_storage);
        self.settle();
        segment
    }

    // Keeps the timer running exactly while something waits for the peer.
    pub(super) fn settle(&mut self) {
        let sending = match self.state {
            State::SynSent
            | State::SynReceived
            | State::Established
            | State::FinWait1
            | State::CloseWait
            | State::Closing
            | State::LastAck => true,
            State::FinWait2 | State::TimeWait | State::Closed => false,
        };
        let outstanding = self.send_next != self.unacknowledged;
        let blocked =
            (self.send_ring.length() > 0 || self.send_closed) && self.next_send().is_none();
        if sending && (outstanding || blocked) {
            let doublings = self.backoff.saturating_add(self.probes);
            let expiry = self
                .clock
                .saturating_add(self.round_trip.backed_off(doublings));
            self.retransmit_at.get_or_insert(expiry);
        } else {
            self.retransmit_at = None;
        }
    }

    fn act<'a>(&mut self, send_storage: &'a [u8]) -> Result<Option<Segment<'a>>, ring::Error> {
        while let Some((at, action)) = self.next_action() {
            if at > self.clock {
                break;
            }
            match action {
                Action::TimeOut => {
                    if let Some(probe) = self.time_out() {
                        return Ok(Some(Segment::empty(probe)));
                    }
                }
                Action::Synchronize => return Ok(Some(Segment::empty(self.synchronize()))),
                Action::Send(piece) => return self.send(piece, send_storage).map(Some),
                Action::Acknowledge => return Ok(Some(Segment::empty(self.acknowledge()))),
                Action::Expire => self.finish(End::Finished),
            }
        }
        Ok(None)
    }

    // On a tie the first wins: a lost segment before new data, and data before a bare ACK.
    fn next_action(&self) -> Option<(u64, Action)> {
        let send = self.next_send().map(|action| (self.clock, action));
        let widen = matches!(
            self.state,
            State::Established | State::FinWait1 | State::FinWait2
        ) && self.may_widen_window();
        let acknowledge = if widen {
            Some(self.clock)
        } else {
            self.acknowledge_at
        };
        [
            self.retransmit_at.map(|at| (at, Action::TimeOut)),
            send,
            acknowledge.map(|at| (at, Action::Acknowledge)),
            self.expire_at.map(|at| (at, Action::Expire)),
        ]
        .into_iter()
        .flatten()
        .map(|(at, action)| (at.max(self.clock), action))
        .min_by_key(|(at, _)| *at)
    }

    fn next_send(&self) -> Option<Action> {
        match self.state {
            State::SynSent | State::SynReceived => {
                return (self.send_next == self.unacknowledged).then_some(Action::Synchronize);
            }
            State::Established
            | State::FinWait1
            | State::CloseWait
            | State::Closing
            | State::LastAck => {}
            State::FinWait2 | State::TimeWait | State::Closed => return None,
        }
        let stored = count(self.send_ring.length());
        let (offset, window) = if self.send_first {
            (0, self.send_window)
        } else {
            (
                self.send_next.count_since(self.unacknowledged),
                self.send_window.min(self.congestion.window()),
            )
        };
        // Once the FIN has gone the offset is one past the data.
        let queued = stored.checked_sub(offset)?;
        let length = queued.min(window.saturating_sub(offset)).min(self.segment);
        let last = length == queued;
        // A FIN takes no buffer at the peer, so it may lie on the edge of the window.
        let fin = self.send_closed && last && stored <= self.send_window;
        let alone = offset == 0 || !self.policy.nagle;
        let again = self.send_next != self.send_highest;
        let worthwhile = self.send_first
            || length == self.segment
            || last && (alone || again || self.send_closed)
            || alone && length >= self.largest_send_window / 2;
        ((length > 0 || fin) && worthwhile).then_some(Action::Send(Piece {
            offset,
            length,
            fin,
        }))
    }

    // Returns a window probe, or prepares the state for what `next_send` should send again.
    fn time_out(&mut self) -> Option<Header> {
        self.retransmit_at = None;
        // Time alone would end a connection whose own service had stalled before it tried again.
        if self.backoff.saturating_add(self.probes) >= EXPIRIES_BEFORE_GIVING_UP
            && self.unanswered_since.is_some_and(|since| {
                self.clock.saturating_sub(since) >= self.policy.give_up_after_ns
            })
        {
            self.finish(End::TimedOut);
            return None;
        }
        let opening = matches!(self.state, State::SynSent | State::SynReceived);
        if !opening && self.send_window == 0 && self.send_ring.length() > 0 {
            self.send_next = self.unacknowledged;
            self.timed = None;
            self.probes = self.probes.saturating_add(1);
            self.unanswered_since.get_or_insert(self.clock);
            return Some(self.probe());
        }
        let flight = self.send_next.count_since(self.unacknowledged);
        if flight > 0 {
            self.send_next = self.unacknowledged;
            self.timed = None;
            self.backoff = self.backoff.saturating_add(1);
            if opening {
                self.syn_lost = true;
            } else {
                self.congestion.time_out(flight, self.send_highest);
            }
        }
        self.send_first = !opening;
        None
    }

    // An old number makes the peer answer. It may ignore the rest, so nothing here counts as told.
    fn probe(&self) -> Header {
        let window = self.receive_window() >> self.receive_shift();
        self.header(
            SequenceNumber(self.unacknowledged.0.wrapping_sub(1)),
            Flags::ACK,
            u16::try_from(window).unwrap_or(u16::MAX),
        )
    }

    fn synchronize(&mut self) -> Header {
        let end = self.unacknowledged.advance(1);
        self.timed = (self.send_highest == self.unacknowledged).then_some(Timed {
            end,
            sent_at: self.clock,
        });
        self.send_next = end;
        self.send_highest = end;
        self.note_sent();
        let answering = self.state == State::SynReceived;
        opening_header(
            self.local,
            self.remote,
            self.unacknowledged,
            answering.then_some(self.receive_next),
            self.receive_ring.capacity(),
            !answering || self.scale.is_some(),
        )
    }

    fn send<'a>(
        &mut self,
        Piece {
            offset,
            length,
            fin,
        }: Piece,
        send_storage: &'a [u8],
    ) -> Result<Segment<'a>, ring::Error> {
        let payload = self
            .send_ring
            .read(send_storage, offset as usize, length as usize)?;
        let sequence = self.unacknowledged.advance(offset);
        let end = sequence.advance(length + u32::from(fin));
        // An answer to anything sent twice would not say which copy it answers.
        if sequence != self.send_highest {
            self.timed = None;
        } else if self.timed.is_none() {
            self.timed = Some(Timed {
                end,
                sent_at: self.clock,
            });
        }
        if self.send_highest.is_before(end) {
            self.send_highest = end;
        }
        if self.send_next.is_before(end) {
            self.send_next = end;
        }
        if self.send_first {
            self.resent = end;
        }
        self.send_first = false;
        self.note_sent();

        let mut flags = Flags::ACK;
        if length > 0 && offset + length == count(self.send_ring.length()) {
            flags = flags | Flags::PSH;
        }
        if fin {
            flags = flags | Flags::FIN;
            self.state = match self.state {
                State::Established => State::FinWait1,
                State::CloseWait => State::LastAck,
                state => state,
            };
        }
        Ok(Segment {
            header: self.acknowledging_header(sequence, flags),
            payload,
        })
    }

    fn note_sent(&mut self) {
        self.last_sent = self.clock;
        self.unanswered_since.get_or_insert(self.clock);
    }
}
