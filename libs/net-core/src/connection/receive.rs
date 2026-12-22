use crate::congestion::Congestion;
use crate::ring;
use crate::round_trip::RoundTrip;
use crate::sequence::SequenceNumber;
use crate::wire::tcp::{Flags, Header};

use super::{
    ACKNOWLEDGMENT_DELAY_NS, Connection, End, State, TIME_WAIT_NS, count, refuse, segment_length,
};

enum Stop {
    Answered(Option<Header>),
    Failed(ring::Error),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unexpected {
    Synchronize,
    Probe,
    Stray,
}

impl From<ring::Error> for Stop {
    fn from(error: ring::Error) -> Self {
        Self::Failed(error)
    }
}

impl Connection {
    // Returns the ACK or reset to send at once. Every other answer waits for `transmit`.
    pub fn receive(
        &mut self,
        now: u64,
        header: &Header,
        payload: &[u8],
        receive_storage: &mut [u8],
    ) -> Result<Option<Header>, ring::Error> {
        if receive_storage.len() != self.receive_ring.capacity() {
            return Err(ring::Error::Storage);
        }
        self.observe(now);
        let outcome = match self.state {
            State::Closed => Ok(refuse(header, payload.len())),
            State::SynSent => self.process_opening(header, payload, receive_storage),
            _ => self.process(header, payload, receive_storage),
        };
        self.settle();
        match outcome {
            Ok(answer) | Err(Stop::Answered(answer)) => Ok(answer),
            Err(Stop::Failed(error)) => Err(error),
        }
    }

    fn process_opening(
        &mut self,
        header: &Header,
        payload: &[u8],
        receive_storage: &mut [u8],
    ) -> Result<Option<Header>, Stop> {
        let acknowledged = header.flags.contains(Flags::ACK);
        if acknowledged && !self.acknowledges_syn(header) {
            return Ok(refuse(header, payload.len()));
        }
        if header.flags.contains(Flags::RST) {
            if acknowledged {
                self.finish(End::Refused);
            }
            return Ok(None);
        }
        if !header.flags.contains(Flags::SYN) {
            return Ok(None);
        }
        let initial = SequenceNumber(header.sequence);
        self.start_receiving(initial, header.maximum_segment_size, header.window_scale);
        if !acknowledged {
            self.set_send_window(header, u32::from(header.window));
            self.state = State::SynReceived;
            self.send_next = self.unacknowledged;
            return Ok(None);
        }
        self.establish(header, u32::from(header.window));
        self.acknowledge_at = Some(self.clock);
        self.accept_payload(initial.advance(1), header, payload, receive_storage)
    }

    // The steps of RFC 9293 section 3.10.7.4, in its order.
    fn process(
        &mut self,
        header: &Header,
        payload: &[u8],
        receive_storage: &mut [u8],
    ) -> Result<Option<Header>, Stop> {
        let length = segment_length(header, payload.len());
        self.check_sequence(header, payload.len(), length)?;
        self.check_reset(header)?;
        self.check_synchronize(header)?;
        self.check_acknowledgment(header, payload.len(), length)?;
        // Urgent data has no step of its own, because it is delivered in line.
        let start = SequenceNumber(header.sequence);
        self.accept_payload(start, header, payload, receive_storage)
    }

    fn check_sequence(
        &mut self,
        header: &Header,
        payload_length: usize,
        length: u32,
    ) -> Result<(), Stop> {
        let start = SequenceNumber(header.sequence);
        let window = self.receive_window();
        let acceptable = if length == 0 {
            // A peer that filled the window, or probed past it, still sends ACKs that count.
            start.is_in_window(self.receive_next, window.saturating_add(2))
        } else {
            start == self.receive_next
                || start.is_in_window(self.receive_next, window)
                || start
                    .advance(length - 1)
                    .is_in_window(self.receive_next, window)
        };
        if acceptable {
            return Ok(());
        }
        if header.flags.contains(Flags::RST) {
            return Err(Stop::Answered(None));
        }
        let end = start.advance(length);
        if self.state == State::TimeWait
            && header.flags.contains(Flags::FIN)
            && end == self.receive_next
        {
            self.expire_at = Some(self.clock.saturating_add(TIME_WAIT_NS));
        }
        // An answer to an empty segment is itself empty, so without a limit two connections whose
        // numbers were forged apart would answer each other for ever.
        let unexpected = if header.flags.contains(Flags::SYN) {
            Unexpected::Synchronize
        } else if length > 0 {
            // A peer may repeat its FIN on every ACK until it hears of it, and those ACKs count.
            if end == self.receive_next {
                self.check_acknowledgment(header, payload_length, length)?;
            }
            return Err(Stop::Answered(Some(self.acknowledge())));
        } else if start.advance(1) == self.receive_next {
            Unexpected::Probe
        } else {
            Unexpected::Stray
        };
        Err(Stop::Answered(self.challenge(unexpected)))
    }

    fn check_reset(&mut self, header: &Header) -> Result<(), Stop> {
        if !header.flags.contains(Flags::RST) {
            return Ok(());
        }
        if header.sequence != self.receive_next.0 {
            return Err(Stop::Answered(self.challenge(Unexpected::Stray)));
        }
        self.finish(match self.state {
            State::SynReceived => End::Refused,
            State::TimeWait => End::Finished,
            _ => End::Reset,
        });
        Err(Stop::Answered(None))
    }

    fn check_synchronize(&mut self, header: &Header) -> Result<(), Stop> {
        if header.flags.contains(Flags::SYN) {
            return Err(Stop::Answered(self.challenge(Unexpected::Synchronize)));
        }
        Ok(())
    }

    fn check_acknowledgment(
        &mut self,
        header: &Header,
        payload_length: usize,
        length: u32,
    ) -> Result<(), Stop> {
        if !header.flags.contains(Flags::ACK) {
            return Err(Stop::Answered(None));
        }
        let window = u32::from(header.window) << self.scale.map_or(0, |scale| scale.send);
        if self.state == State::SynReceived {
            if !self.acknowledges_syn(header) {
                return Err(Stop::Answered(refuse(header, payload_length)));
            }
            self.establish(header, window);
            return Ok(());
        }
        let acknowledgment = SequenceNumber(header.acknowledgment);
        let flight = self.send_highest.count_since(self.unacknowledged);
        let oldest = SequenceNumber(self.unacknowledged.0.wrapping_sub(self.largest_send_window));
        if !acknowledgment.is_in_window(oldest, self.largest_send_window + flight + 1) {
            return Err(Stop::Answered(self.challenge(Unexpected::Stray)));
        }
        if self.unacknowledged.is_before(acknowledgment) {
            self.advance_unacknowledged(acknowledgment)?;
        } else if acknowledgment == self.unacknowledged
            && flight > 0
            && length == 0
            && window == self.send_window
            && window > 0
            && self
                .congestion
                .acknowledge_duplicate(self.unacknowledged, self.send_highest)
        {
            self.send_first = true;
            self.resent = self.unacknowledged;
        }
        if self.unacknowledged == acknowledgment {
            self.update_send_window(header, window);
        }
        if self.unacknowledged == self.send_highest {
            match self.state {
                State::FinWait1 => self.state = State::FinWait2,
                State::Closing => self.enter_time_wait(),
                State::LastAck => {
                    self.finish(End::Finished);
                    return Err(Stop::Answered(None));
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn accept_payload(
        &mut self,
        start: SequenceNumber,
        header: &Header,
        payload: &[u8],
        receive_storage: &mut [u8],
    ) -> Result<Option<Header>, Stop> {
        let has_fin = header.flags.contains(Flags::FIN);
        let receiving = matches!(
            self.state,
            State::Established | State::FinWait1 | State::FinWait2
        );
        if !receiving || payload.is_empty() && !has_fin {
            return Ok(None);
        }
        let had_gap = !self.ranges.is_empty();
        let ready = self.accept_text(start, payload, receive_storage)?;
        let finished = self.accept_fin(has_fin.then(|| start.advance(count(payload.len()))));
        if ready == 0 && !finished {
            return Ok(Some(self.acknowledge()));
        }
        self.received_unacknowledged = self.received_unacknowledged.saturating_add(ready);
        let due = if had_gap || finished || self.received_unacknowledged >= 2 * self.segment {
            self.clock
        } else {
            self.clock.saturating_add(ACKNOWLEDGMENT_DELAY_NS)
        };
        self.acknowledge_at = Some(self.acknowledge_at.map_or(due, |at| at.min(due)));
        Ok(None)
    }

    // Returns how far the text moved the next expected number.
    fn accept_text(
        &mut self,
        start: SequenceNumber,
        payload: &[u8],
        receive_storage: &mut [u8],
    ) -> Result<u32, ring::Error> {
        let (old, offset) = if start.is_before(self.receive_next) {
            (self.receive_next.count_since(start), 0)
        } else {
            (0, start.count_since(self.receive_next))
        };
        let window = self.receive_window();
        let limit = self
            .peer_fin
            .map_or(window, |fin| fin.count_since(self.receive_next).min(window));
        let room = limit.saturating_sub(offset) as usize;
        let text = payload.get(old as usize..).unwrap_or_default();
        let text = text.get(..room).unwrap_or(text);
        let written = self
            .receive_ring
            .write(receive_storage, offset as usize, text)?;
        self.ranges.insert(offset as usize, written);
        let ready = self.ranges.take_prefix();
        self.receive_ring.extend(ready)?;
        self.receive_next = self.receive_next.advance(count(ready));
        Ok(count(ready))
    }

    // Returns whether the peer's FIN, from this segment or an earlier one, has come in order.
    fn accept_fin(&mut self, fin: Option<SequenceNumber>) -> bool {
        if let Some(fin) = fin
            && fin.count_since(self.receive_next) <= self.receive_window()
        {
            self.peer_fin.get_or_insert(fin);
        }
        let Some(fin) = self.peer_fin else {
            return false;
        };
        if self.receive_next.is_before(fin) {
            return false;
        }
        self.peer_fin = None;
        // Data already held may run past a FIN that contradicts it; the data stands.
        if fin != self.receive_next {
            return false;
        }
        self.receive_next = self.receive_next.advance(1);
        if self.receive_edge.is_before(self.receive_next) {
            self.receive_edge = self.receive_next;
        }
        self.peer_finished = true;
        match self.state {
            State::Established => self.state = State::CloseWait,
            State::FinWait1 => self.state = State::Closing,
            State::FinWait2 => self.enter_time_wait(),
            _ => {}
        }
        true
    }

    fn acknowledges_syn(&self, header: &Header) -> bool {
        let sent = self.send_highest.count_since(self.unacknowledged);
        SequenceNumber(header.acknowledgment).is_in_window(self.unacknowledged.advance(1), sent)
    }

    fn establish(&mut self, header: &Header, window: u32) {
        self.unacknowledged = self.send_highest;
        self.send_next = self.send_highest;
        self.take_round_trip_sample();
        self.congestion = if self.syn_lost {
            self.round_trip = RoundTrip::after_lost_syn();
            Congestion::after_lost_syn(self.segment)
        } else {
            Congestion::new(self.segment)
        };
        self.backoff = 0;
        self.retransmit_at = None;
        self.unanswered_since = None;
        self.set_send_window(header, window);
        self.state = State::Established;
    }

    fn advance_unacknowledged(
        &mut self,
        acknowledgment: SequenceNumber,
    ) -> Result<(), ring::Error> {
        let advance = acknowledgment.count_since(self.unacknowledged);
        // Our FIN is the one number acknowledged that is not in the ring.
        let data = self.send_ring.length().min(advance as usize);
        self.send_ring.consume(data)?;
        self.unacknowledged = acknowledgment;
        if self.send_next.is_before(acknowledgment) {
            self.send_next = acknowledgment;
        }
        // Holds the right edge still until the segment is known to be new enough to move it.
        self.send_window = self.send_window.saturating_sub(advance);
        self.take_round_trip_sample();
        self.retransmit_at = None;
        self.unanswered_since = None;
        let lost = self
            .congestion
            .acknowledge(advance, acknowledgment, self.send_highest);
        // An ACK inside the segment sent again says nothing about the one after it.
        self.send_first = lost && self.resent.is_at_or_before(acknowledgment);
        Ok(())
    }

    fn take_round_trip_sample(&mut self) {
        if let Some(timed) = self.timed
            && timed.end.is_at_or_before(self.unacknowledged)
        {
            self.round_trip
                .sample(self.clock.saturating_sub(timed.sent_at));
            self.backoff = 0;
            self.timed = None;
        }
    }

    fn update_send_window(&mut self, header: &Header, window: u32) {
        let was_closed = self.send_window == 0;
        let sequence = SequenceNumber(header.sequence);
        let acknowledgment = SequenceNumber(header.acknowledgment);
        if self.window_sequence.is_before(sequence)
            || self.window_sequence == sequence
                && self.window_acknowledgment.is_at_or_before(acknowledgment)
        {
            self.set_send_window(header, window);
        }
        // A closed window may stay closed for as long as the peer keeps answering.
        if was_closed || self.send_window == 0 {
            self.unanswered_since = None;
        }
        if was_closed && self.send_window > 0 {
            self.probes = 0;
            if self.send_next == self.unacknowledged {
                self.retransmit_at = None;
            }
        }
    }

    fn set_send_window(&mut self, header: &Header, window: u32) {
        self.send_window = window;
        self.largest_send_window = self.largest_send_window.max(window);
        self.window_sequence = SequenceNumber(header.sequence);
        self.window_acknowledgment = SequenceNumber(header.acknowledgment);
    }

    fn challenge(&mut self, unexpected: Unexpected) -> Option<Header> {
        let limit = match unexpected {
            Unexpected::Synchronize => &mut self.synchronize_answers,
            Unexpected::Probe => &mut self.probe_answers,
            Unexpected::Stray => &mut self.stray_answers,
        };
        limit.admit(self.clock).then(|| self.acknowledge())
    }
}
