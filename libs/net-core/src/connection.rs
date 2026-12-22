mod receive;
#[cfg(test)]
mod tests;
mod transmit;

use core::fmt;
use core::net::SocketAddrV4;

use crate::congestion::Congestion;
use crate::ranges::Ranges;
use crate::ring::{self, ByteRing};
use crate::round_trip::{RoundTrip, SECOND_NS};
use crate::sequence::SequenceNumber;
use crate::wire::tcp::{Flags, Header};

pub use transmit::Segment;

const DEFAULT_SEGMENT: u16 = 536;
// Below this a peer could make each byte it reads cost a whole frame.
const MINIMUM_SEGMENT: u16 = 88;
const MAXIMUM_SEGMENT: u16 = 1460;
const MAXIMUM_SCALE: u8 = 14;
// Without timestamps an old duplicate is only refused by falling outside the window.
const MAXIMUM_RECEIVE_WINDOW: u32 = 0xffff << 4;

pub(crate) const TIME_WAIT_NS: u64 = 60 * SECOND_NS;
const ACKNOWLEDGMENT_DELAY_NS: u64 = SECOND_NS / 25;
const GIVE_UP_AFTER_NS: u64 = 180 * SECOND_NS;
const EXPIRIES_BEFORE_GIVING_UP: u8 = 3;
const ANSWER_PERIOD_NS: u64 = 5 * SECOND_NS;
const ANSWERS_PER_PERIOD: u8 = 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    SynSent,
    SynReceived,
    Established,
    FinWait1,
    FinWait2,
    CloseWait,
    Closing,
    LastAck,
    TimeWait,
    Closed,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum End {
    Finished,
    Aborted,
    Refused,
    Reset,
    TimedOut,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Status {
    pub state: State,
    pub readable: usize,
    pub writable: usize,
    // No byte will follow the readable ones.
    pub peer_finished: bool,
    pub end: Option<End>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Ring(ring::Error),
    Closed,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ring(error) => error.fmt(formatter),
            Self::Closed => formatter.write_str("connection closed for sending"),
        }
    }
}

impl core::error::Error for Error {}

impl From<ring::Error> for Error {
    fn from(error: ring::Error) -> Self {
        Self::Ring(error)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Capacity {
    pub send: usize,
    pub receive: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Policy {
    pub nagle: bool,
    // How long a peer may leave sent data, a SYN or a window probe unanswered.
    pub give_up_after_ns: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            nagle: true,
            give_up_after_ns: GIVE_UP_AFTER_NS,
        }
    }
}

// A SYN that a listener has answered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct HalfOpen {
    pub local: SocketAddrV4,
    pub remote: SocketAddrV4,
    pub initial_send: SequenceNumber,
    pub initial_receive: SequenceNumber,
    pub maximum_segment_size: Option<u16>,
    pub window_scale: Option<u8>,
    pub answered_at: u64,
    pub retries: u8,
}

impl HalfOpen {
    pub fn answer(&self, receive_capacity: usize) -> Header {
        opening_header(
            self.local,
            self.remote,
            self.initial_send,
            Some(self.initial_receive.advance(1)),
            receive_capacity,
            self.window_scale.is_some(),
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct WindowScale {
    send: u8,
    receive: u8,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Timed {
    end: SequenceNumber,
    sent_at: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct AnswerLimit {
    since: u64,
    given: u8,
}

impl AnswerLimit {
    const fn admit(&mut self, now: u64) -> bool {
        if now.saturating_sub(self.since) >= ANSWER_PERIOD_NS {
            *self = Self {
                since: now,
                given: 0,
            };
        }
        let admitted = self.given < ANSWERS_PER_PERIOD;
        if admitted {
            self.given += 1;
        }
        admitted
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Connection {
    pub policy: Policy,
    local: SocketAddrV4,
    remote: SocketAddrV4,
    state: State,
    end: Option<End>,
    // The latest time any call has brought, so that time never runs backwards here.
    clock: u64,

    send_ring: ByteRing,
    unacknowledged: SequenceNumber,
    // Goes back to `unacknowledged` when the timer expires; `send_highest` does not.
    send_next: SequenceNumber,
    send_highest: SequenceNumber,
    send_window: u32,
    largest_send_window: u32,
    window_sequence: SequenceNumber,
    window_acknowledgment: SequenceNumber,
    segment: u32,
    scale: Option<WindowScale>,
    send_closed: bool,
    // Send from the first unacknowledged byte, whatever the congestion window or segment size.
    send_first: bool,
    // The end of the last segment that was.
    resent: SequenceNumber,

    receive_ring: ByteRing,
    ranges: Ranges,
    receive_next: SequenceNumber,
    // The right edge of the widest window offered. It never moves left.
    receive_edge: SequenceNumber,
    peer_fin: Option<SequenceNumber>,
    peer_finished: bool,
    received_unacknowledged: u32,

    congestion: Congestion,
    round_trip: RoundTrip,
    timed: Option<Timed>,
    syn_lost: bool,
    backoff: u8,
    probes: u8,
    last_sent: u64,
    unanswered_since: Option<u64>,

    retransmit_at: Option<u64>,
    acknowledge_at: Option<u64>,
    expire_at: Option<u64>,

    // Counted apart, so strays that anyone can forge do not use up the answers a real peer needs.
    synchronize_answers: AnswerLimit,
    probe_answers: AnswerLimit,
    stray_answers: AnswerLimit,
}

impl Connection {
    pub fn open(
        now: u64,
        local: SocketAddrV4,
        remote: SocketAddrV4,
        initial_send: SequenceNumber,
        capacity: Capacity,
    ) -> Self {
        let answers = AnswerLimit {
            since: now,
            given: 0,
        };
        Self {
            policy: Policy::default(),
            local,
            remote,
            state: State::SynSent,
            end: None,
            clock: now,
            send_ring: ByteRing::new(capacity.send),
            unacknowledged: initial_send,
            send_next: initial_send,
            send_highest: initial_send,
            send_window: 0,
            largest_send_window: 0,
            window_sequence: SequenceNumber(0),
            window_acknowledgment: initial_send,
            segment: u32::from(DEFAULT_SEGMENT),
            scale: None,
            send_closed: false,
            send_first: false,
            resent: initial_send,
            receive_ring: ByteRing::new(capacity.receive),
            ranges: Ranges::default(),
            receive_next: SequenceNumber(0),
            receive_edge: SequenceNumber(0),
            peer_fin: None,
            peer_finished: false,
            received_unacknowledged: 0,
            congestion: Congestion::new(u32::from(DEFAULT_SEGMENT)),
            round_trip: RoundTrip::new(),
            timed: None,
            syn_lost: false,
            backoff: 0,
            probes: 0,
            last_sent: now,
            unanswered_since: None,
            retransmit_at: None,
            acknowledge_at: None,
            expire_at: None,
            synchronize_answers: answers,
            probe_answers: answers,
            stray_answers: answers,
        }
    }

    // The segment that acknowledges the answer goes to `receive` next, which establishes this.
    pub fn accept(half_open: &HalfOpen, capacity: Capacity) -> Self {
        let mut connection = Self::open(
            half_open.answered_at,
            half_open.local,
            half_open.remote,
            half_open.initial_send,
            capacity,
        );
        connection.state = State::SynReceived;
        connection.send_next = half_open.initial_send.advance(1);
        connection.send_highest = connection.send_next;
        connection.syn_lost = half_open.retries > 0;
        connection.timed = (half_open.retries == 0).then_some(Timed {
            end: connection.send_next,
            sent_at: half_open.answered_at,
        });
        connection.unanswered_since = Some(half_open.answered_at);
        connection.start_receiving(
            half_open.initial_receive,
            half_open.maximum_segment_size,
            half_open.window_scale,
        );
        connection.settle();
        connection
    }

    // Whether a segment that starts at this number may still be on its way to the peer.
    pub(crate) fn is_outstanding(&self, sequence: SequenceNumber) -> bool {
        let flight = self.send_highest.count_since(self.unacknowledged);
        sequence.is_in_window(self.unacknowledged, flight)
    }

    // The network says nobody is there. Only an unanswered SYN believes it.
    pub(crate) fn refuse_opening(&mut self) {
        if self.state == State::SynSent {
            self.finish(End::Refused);
        }
    }

    pub const fn local(&self) -> SocketAddrV4 {
        self.local
    }

    pub const fn remote(&self) -> SocketAddrV4 {
        self.remote
    }

    pub const fn status(&self) -> Status {
        Status {
            state: self.state,
            readable: self.receive_ring.length(),
            writable: if self.may_write() {
                self.send_ring.free()
            } else {
                0
            },
            peer_finished: self.peer_finished,
            end: self.end,
        }
    }

    // Bytes written before the handshake ends wait for it.
    pub fn write(
        &mut self,
        now: u64,
        send_storage: &mut [u8],
        data: &[u8],
    ) -> Result<usize, Error> {
        if !self.may_write() {
            return Err(Error::Closed);
        }
        let count = self.send_ring.append(send_storage, data)?;
        self.observe(now);
        self.settle();
        Ok(count)
    }

    // Received bytes stay readable after the connection has ended.
    pub fn read(&mut self, receive_storage: &[u8], out: &mut [u8]) -> Result<usize, ring::Error> {
        let [first, second] = self.receive_ring.read(receive_storage, 0, out.len())?;
        let (head, tail) = out.split_at_mut(first.len());
        head.copy_from_slice(first);
        tail[..second.len()].copy_from_slice(second);
        let count = first.len() + second.len();
        self.receive_ring.consume(count)?;
        Ok(count)
    }

    // Ends sending once everything written has gone. Reading goes on until the peer finishes.
    pub fn close(&mut self, now: u64) {
        self.observe(now);
        match self.state {
            State::Closed => {}
            State::SynSent if self.send_ring.length() == 0 => self.finish(End::Finished),
            _ => {
                self.send_closed = true;
                self.settle();
            }
        }
    }

    // The reset to send at once, if the peer still holds a connection to reset.
    #[must_use]
    pub fn abort(&mut self) -> Option<Header> {
        let reset = match self.state {
            State::SynReceived
            | State::Established
            | State::FinWait1
            | State::FinWait2
            | State::CloseWait => {
                let sequence = self.acknowledging_sequence();
                Some(Header {
                    acknowledgment: 0,
                    ..self.header(sequence, Flags::RST, 0)
                })
            }
            State::SynSent | State::Closing | State::LastAck | State::TimeWait | State::Closed => {
                None
            }
        };
        if self.state != State::Closed {
            self.finish(End::Aborted);
        }
        reset
    }

    const fn may_write(&self) -> bool {
        !self.send_closed
            && matches!(
                self.state,
                State::SynSent | State::SynReceived | State::Established | State::CloseWait
            )
    }

    fn observe(&mut self, now: u64) {
        self.clock = self.clock.max(now);
    }

    fn finish(&mut self, end: End) {
        self.state = State::Closed;
        self.end = Some(end);
        self.retransmit_at = None;
        self.acknowledge_at = None;
        self.expire_at = None;
    }

    fn enter_time_wait(&mut self) {
        self.state = State::TimeWait;
        self.expire_at = Some(self.clock.saturating_add(TIME_WAIT_NS));
    }

    fn start_receiving(
        &mut self,
        initial: SequenceNumber,
        maximum_segment_size: Option<u16>,
        window_scale: Option<u8>,
    ) {
        let capacity = self.receive_ring.capacity();
        self.receive_next = initial.advance(1);
        self.receive_edge = self
            .receive_next
            .advance(u32::from(opening_window(capacity)));
        self.segment = u32::from(
            maximum_segment_size
                .unwrap_or(DEFAULT_SEGMENT)
                .clamp(MINIMUM_SEGMENT, MAXIMUM_SEGMENT),
        );
        self.scale = window_scale.map(|shift| WindowScale {
            send: shift.min(MAXIMUM_SCALE),
            receive: receive_scale(capacity),
        });
    }

    fn receive_window(&self) -> u32 {
        self.receive_edge.count_since(self.receive_next)
    }

    fn receive_shift(&self) -> u8 {
        self.scale.map_or(0, |scale| scale.receive)
    }

    fn receive_space(&self) -> u32 {
        count(self.receive_ring.free())
            .min(MAXIMUM_RECEIVE_WINDOW)
            .min(u32::from(u16::MAX) << self.receive_shift())
    }

    // Moving the edge only by a worthwhile step keeps the peer from sending slivers.
    fn may_widen_window(&self) -> bool {
        let step = (count(self.receive_ring.capacity()) / 2)
            .min(2 * self.segment)
            .max(1);
        self.receive_space() >= self.receive_window().saturating_add(step)
    }

    fn acknowledge(&mut self) -> Header {
        let sequence = self.acknowledging_sequence();
        self.acknowledging_header(sequence, Flags::ACK)
    }

    // The highest number sent, unless the peer has since taken back the window it lay in. Scaling
    // rounds the announced window down by less than one unit, and our FIN may lie on its edge.
    fn acknowledging_sequence(&self) -> SequenceNumber {
        let flight = self.send_highest.count_since(self.unacknowledged);
        let unit = 1 << self.scale.map_or(0, |scale| scale.send);
        if self.state == State::SynReceived || flight <= self.send_window.saturating_add(unit) {
            self.send_highest
        } else {
            self.unacknowledged.advance(self.send_window)
        }
    }

    fn acknowledging_header(&mut self, sequence: SequenceNumber, flags: Flags) -> Header {
        let window = if self.may_widen_window() {
            self.receive_space()
        } else {
            self.receive_window()
        };
        // Rounding down may announce a little less than was promised, but the edge stays honoured.
        let field = u16::try_from(window >> self.receive_shift()).unwrap_or(u16::MAX);
        let edge = self
            .receive_next
            .advance(u32::from(field) << self.receive_shift());
        if self.receive_edge.is_before(edge) {
            self.receive_edge = edge;
        }
        self.acknowledge_at = None;
        self.received_unacknowledged = 0;
        self.header(sequence, flags, field)
    }

    fn header(&self, sequence: SequenceNumber, flags: Flags, window: u16) -> Header {
        Header {
            source_port: self.local.port(),
            destination_port: self.remote.port(),
            sequence: sequence.0,
            acknowledgment: self.receive_next.0,
            flags,
            window,
            urgent_pointer: 0,
            maximum_segment_size: None,
            window_scale: None,
        }
    }
}

// The answer to a segment that belongs to no connection.
pub fn refuse(header: &Header, payload_length: usize) -> Option<Header> {
    if header.flags.contains(Flags::RST) {
        return None;
    }
    let (sequence, acknowledgment, flags) = if header.flags.contains(Flags::ACK) {
        (header.acknowledgment, 0, Flags::RST)
    } else {
        let end = SequenceNumber(header.sequence).advance(segment_length(header, payload_length));
        (0, end.0, Flags::RST | Flags::ACK)
    };
    Some(Header {
        source_port: header.destination_port,
        destination_port: header.source_port,
        sequence,
        acknowledgment,
        flags,
        window: 0,
        urgent_pointer: 0,
        maximum_segment_size: None,
        window_scale: None,
    })
}

fn segment_length(header: &Header, payload_length: usize) -> u32 {
    count(payload_length)
        .saturating_add(u32::from(header.flags.contains(Flags::SYN)))
        .saturating_add(u32::from(header.flags.contains(Flags::FIN)))
}

fn opening_header(
    local: SocketAddrV4,
    remote: SocketAddrV4,
    sequence: SequenceNumber,
    acknowledgment: Option<SequenceNumber>,
    receive_capacity: usize,
    scaled: bool,
) -> Header {
    Header {
        source_port: local.port(),
        destination_port: remote.port(),
        sequence: sequence.0,
        acknowledgment: acknowledgment.map_or(0, |number| number.0),
        flags: if acknowledgment.is_some() {
            Flags::SYN | Flags::ACK
        } else {
            Flags::SYN
        },
        window: opening_window(receive_capacity),
        urgent_pointer: 0,
        maximum_segment_size: Some(MAXIMUM_SEGMENT),
        window_scale: scaled.then_some(receive_scale(receive_capacity)),
    }
}

fn opening_window(receive_capacity: usize) -> u16 {
    u16::try_from(receive_capacity).unwrap_or(u16::MAX)
}

fn receive_scale(capacity: usize) -> u8 {
    let window = count(capacity).min(MAXIMUM_RECEIVE_WINDOW);
    let mut shift = 0;
    while window >> shift > u32::from(u16::MAX) {
        shift += 1;
    }
    shift
}

fn count(bytes: usize) -> u32 {
    u32::try_from(bytes).unwrap_or(u32::MAX)
}
