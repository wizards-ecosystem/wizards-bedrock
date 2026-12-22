use core::fmt;
use core::num::NonZeroU64;

use crate::limits::MESSAGE_BYTES;
use crate::message::ENTRIES_AT;
use crate::ring::{self, COMPLETION_BYTES, COMPLETIONS, DATA_BYTES, SUBMISSIONS};
use crate::{Call, wait};

const MAGIC: [u8; 4] = *b"WZLG";
const VERSION: u8 = 1;
pub const HEADER_BYTES: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    BlockCommit = 1,
    Start = 2,
    Time = 3,
    Completion = 4,
    Return = 5,
    Random = 6,
    End = 8,
    Reply = 9,
    Pending = 10,
}

impl Kind {
    const fn from_code(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::BlockCommit,
            2 => Self::Start,
            3 => Self::Time,
            4 => Self::Completion,
            5 => Self::Return,
            6 => Self::Random,
            8 => Self::End,
            9 => Self::Reply,
            10 => Self::Pending,
            _ => return None,
        })
    }

    pub fn header(self, sequence: NonZeroU64, payload: usize) -> Option<[u8; HEADER_BYTES]> {
        let mut header = [0; HEADER_BYTES];
        header[..4].copy_from_slice(&MAGIC);
        header[4] = VERSION;
        header[5] = self as u8;
        header[6..8].copy_from_slice(&u16::try_from(payload).ok()?.to_le_bytes());
        header[8..].copy_from_slice(&sequence.get().to_le_bytes());
        Some(header)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Record<'a> {
    pub kind: Kind,
    pub sequence: NonZeroU64,
    pub payload: &'a [u8],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    // The stream ends inside this record.
    Short,
    Malformed,
}

impl<'a> Record<'a> {
    // The kind a header names and the length of its whole record.
    pub fn head(header: &[u8; HEADER_BYTES]) -> Option<(Kind, usize)> {
        let [m0, m1, m2, m3, version, code, l0, l1, ..] = *header;
        if [m0, m1, m2, m3] != MAGIC || version != VERSION {
            return None;
        }
        let payload = usize::from(u16::from_le_bytes([l0, l1]));
        Some((Kind::from_code(code)?, HEADER_BYTES + payload))
    }

    pub fn write(self, bytes: &mut [u8]) -> Option<()> {
        let (header, payload) = bytes.split_at_mut_checked(HEADER_BYTES)?;
        if payload.len() != self.payload.len() {
            return None;
        }
        header.copy_from_slice(&self.kind.header(self.sequence, self.payload.len())?);
        payload.copy_from_slice(self.payload);
        Some(())
    }

    pub fn read(bytes: &'a [u8]) -> Option<Self> {
        match Self::prefix(bytes) {
            Ok((record, [])) => Some(record),
            _ => None,
        }
    }

    // The first record of a stream and the bytes after it.
    pub fn prefix(bytes: &'a [u8]) -> Result<(Self, &'a [u8]), Fault> {
        let (header, rest) = bytes
            .split_first_chunk::<HEADER_BYTES>()
            .ok_or(Fault::Short)?;
        let (kind, length) = Self::head(header).ok_or(Fault::Malformed)?;
        let [_, _, _, _, _, _, _, _, sequence @ ..] = *header;
        let sequence = NonZeroU64::new(u64::from_le_bytes(sequence)).ok_or(Fault::Malformed)?;
        let (payload, rest) = rest
            .split_at_checked(length - HEADER_BYTES)
            .ok_or(Fault::Short)?;
        Ok((
            Self {
                kind,
                sequence,
                payload,
            },
            rest,
        ))
    }
}

// What a clone starts from beside its snapshot, or what a recorded world goes on from after a
// checkpoint it was captured at.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Start {
    pub ring: u32,
    pub entry: u32,
    pub time_page: u32,
    // Whether the clone was given an endpoint whose peer is outside it.
    pub is_connected: bool,
    // The world left the checkpoint `snapshot` was taken at. A clone of it is this same world.
    pub goes_on: bool,
    pub identity: NonZeroU64,
    pub origin_ns: u64,
    pub key: [u8; 32],
    pub snapshot: [u8; 16],
}

// The world key never prints.
impl fmt::Debug for Start {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Start")
            .field("identity", &self.identity)
            .field("origin_ns", &self.origin_ns)
            .finish_non_exhaustive()
    }
}

impl Start {
    pub const BYTES: usize = 80;
    const CONNECTED: u32 = 1 << 0;
    const GOES_ON: u32 = 1 << 1;

    pub fn encode(&self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        bytes[..4].copy_from_slice(&self.ring.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.entry.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.time_page.to_le_bytes());
        let mut flags = 0;
        if self.is_connected {
            flags |= Self::CONNECTED;
        }
        if self.goes_on {
            flags |= Self::GOES_ON;
        }
        bytes[12..16].copy_from_slice(&flags.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.identity.get().to_le_bytes());
        bytes[24..32].copy_from_slice(&self.origin_ns.to_le_bytes());
        bytes[32..64].copy_from_slice(&self.key);
        bytes[64..].copy_from_slice(&self.snapshot);
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (versions, rest) = bytes.split_first_chunk::<16>()?;
        let (words, rest) = rest.split_first_chunk::<16>()?;
        let (key, snapshot) = rest.split_first_chunk::<32>()?;
        let versions = u128::from_le_bytes(*versions);
        let words = u128::from_le_bytes(*words);
        let flags = (versions >> 96) as u32;
        if flags & !(Self::CONNECTED | Self::GOES_ON) != 0 {
            return None;
        }
        // The world gets its identity as the answer of a call, where a set sign bit is a refusal.
        let identity = NonZeroU64::new(words as u64).filter(|id| id.leading_zeros() != 0)?;
        Some(Self {
            ring: versions as u32,
            entry: (versions >> 32) as u32,
            time_page: (versions >> 64) as u32,
            is_connected: flags & Self::CONNECTED != 0,
            goes_on: flags & Self::GOES_ON != 0,
            identity,
            origin_ns: (words >> 64) as u64,
            key: *key,
            snapshot: snapshot.try_into().ok()?,
        })
    }
}

// Two words before any inbound bytes: a call and its answer, or an ending's kind and detail.
pub const PAIR_BYTES: usize = 16;

pub fn pair(first: u64, second: u64) -> [u8; PAIR_BYTES] {
    (u128::from(first) | u128::from(second) << 64).to_le_bytes()
}

fn split_pair(bytes: &[u8]) -> Option<(u64, u64, &[u8])> {
    let (pair, rest) = bytes.split_first_chunk::<PAIR_BYTES>()?;
    let pair = u128::from_le_bytes(*pair);
    Some((pair as u64, (pair >> 64) as u64, rest))
}

// The bytes a read or a call left in buffer 0: the descriptor's header, then the message.
pub const INBOUND_HEADER: usize = ENTRIES_AT;
const INBOUND_BYTES: usize = INBOUND_HEADER + MESSAGE_BYTES as usize;

const fn is_inbound(bytes: &[u8]) -> bool {
    bytes.is_empty() || bytes.len() >= INBOUND_HEADER && bytes.len() <= INBOUND_BYTES
}

// The ring leaves a completion's last word zero. A log holds there the pending slot the completion
// came from, counted from 1, or 0 when its submission was answered at once.
const SLOT_AT: usize = 24;

pub fn completion(entry: ring::Completion, slot: u32) -> [u8; COMPLETION_BYTES] {
    let mut bytes = entry.encode();
    bytes[SLOT_AT..].copy_from_slice(&u64::from(slot).to_le_bytes());
    bytes
}

// A record of a recorded world, its payload checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    Start(Start),
    Time(u64),
    Completion {
        entry: ring::Completion,
        slot: u32,
        inbound: &'a [u8],
    },
    // The submission waits, and a later record completes it.
    Pending,
    Return {
        call: Call,
        value: u64,
        inbound: &'a [u8],
    },
    Random(&'a [u8]),
    // How the reply half of a `ReplyReceive` ended, which decides whether its right is spent.
    Reply(u32),
    End {
        kind: u64,
        detail: u64,
    },
}

impl<'a> Event<'a> {
    pub fn decode(record: Record<'a>) -> Option<Self> {
        let payload = record.payload;
        Some(match record.kind {
            Kind::BlockCommit => return None,
            Kind::Start => Self::Start(Start::decode(payload)?),
            Kind::Time => Self::Time(u64::from_le_bytes(payload.try_into().ok()?)),
            Kind::Reply => Self::Reply(u32::from_le_bytes(payload.try_into().ok()?)),
            Kind::Completion => {
                let (entry, inbound) = payload.split_first_chunk::<COMPLETION_BYTES>()?;
                let (_, slot) = entry.split_last_chunk::<8>()?;
                let slot = u32::try_from(u64::from_le_bytes(*slot)).ok()?;
                if slot > SUBMISSIONS || !is_inbound(inbound) {
                    return None;
                }
                Self::Completion {
                    entry: ring::Completion::decode(entry),
                    slot,
                    inbound,
                }
            }
            Kind::Pending => {
                if !payload.is_empty() {
                    return None;
                }
                Self::Pending
            }
            Kind::Return => {
                let (number, value, inbound) = split_pair(payload)?;
                let call = Call::decode(number);
                if matches!(call, Call::Unknown(_)) || !is_inbound(inbound) {
                    return None;
                }
                Self::Return {
                    call,
                    value,
                    inbound,
                }
            }
            Kind::Random => {
                if payload.is_empty() || payload.len() > RANDOM_BYTES {
                    return None;
                }
                Self::Random(payload)
            }
            Kind::End => match split_pair(payload)? {
                (kind @ wait::EXITED..=wait::KILLED, detail, []) => Self::End { kind, detail },
                _ => return None,
            },
        })
    }
}

// The most bytes one `Random` record carries; a larger draw takes several.
pub const RANDOM_BYTES: usize = 256;

pub const START_BYTES: usize = HEADER_BYTES + Start::BYTES;
pub const TIME_BYTES: usize = HEADER_BYTES + size_of::<u64>();
pub const END_BYTES: usize = HEADER_BYTES + PAIR_BYTES;

// The longest record of a log.
pub const RECORD_BYTES: usize = HEADER_BYTES + COMPLETION_BYTES + INBOUND_BYTES;

// The most one gate call appends between two waits. Each completion took one of the ring's
// completion slots, and only the submissions of this call draw random bytes.
pub const TURN_BYTES: usize = {
    let entry = HEADER_BYTES + COMPLETION_BYTES;
    let draw = entry + DATA_BYTES + DATA_BYTES.div_ceil(RANDOM_BYTES) * HEADER_BYTES;
    let read = entry + INBOUND_BYTES;
    let submissions = SUBMISSIONS as usize;
    let returned = HEADER_BYTES + PAIR_BYTES + INBOUND_BYTES;
    START_BYTES
        + TIME_BYTES
        + submissions * draw
        + (COMPLETIONS as usize - submissions) * read
        + returned
};

// What a replay found wrong with the first record it could not follow. The last `LogAdvance` of its
// log answers with it, or with 0 when nothing was wrong.
pub mod check {
    // Not a whole, valid record.
    pub const FORMAT: u64 = 1;
    pub const SEQUENCE: u64 = 2;
    // The world reached a point that writes another kind of record.
    pub const KIND: u64 = 3;
    pub const TIME: u64 = 4;
    pub const COMPLETION: u64 = 5;
    pub const RETURN: u64 = 6;
    pub const REPLY: u64 = 7;
    pub const ENDING: u64 = 8;
}

// The least memory a log works in.
pub const LOG_BYTES: usize = START_BYTES + TURN_BYTES + END_BYTES;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_stream_is_read_record_by_record_and_refuses_what_no_kernel_wrote() {
        let start = Start {
            ring: 8,
            entry: 4,
            time_page: 3,
            is_connected: true,
            goes_on: true,
            identity: NonZeroU64::MIN,
            origin_ns: 7_000_000,
            key: [0xA5; 32],
            snapshot: [0x5A; 16],
        };
        let started = start.encode();
        let bad_kind = pair(wait::KILLED + 1, 0);
        let mut stream = [0; 2 * HEADER_BYTES + Start::BYTES + PAIR_BYTES];
        let (first, second) = stream.split_at_mut(START_BYTES);
        let record = |kind, sequence, payload| Record {
            kind,
            sequence: NonZeroU64::new(sequence).unwrap(),
            payload,
        };
        record(Kind::Start, 1, &started).write(first).unwrap();
        record(Kind::End, 2, &bad_kind).write(second).unwrap();

        let (head, rest) = Record::prefix(&stream).unwrap();
        assert!(Event::decode(head) == Some(Event::Start(start)));
        let (tail, end) = Record::prefix(rest).unwrap();
        assert_eq!((tail.sequence.get(), end), (2, &[][..]));
        assert!(Event::decode(tail).is_none());

        for cut in 0..START_BYTES {
            assert_eq!(Record::prefix(&stream[..cut]), Err(Fault::Short));
        }
        stream[5] = 0;
        assert_eq!(Record::prefix(&stream), Err(Fault::Malformed));
        for payload in [&[0; 79][..], &[0; 80], &[0xFF; 80], &[0; 81]] {
            assert!(Event::decode(record(Kind::Start, 1, payload)).is_none());
        }
        for (kind, payload) in [
            (Kind::Time, &[0; 7][..]),
            (Kind::Completion, &[0; COMPLETION_BYTES + 1]),
            (Kind::Completion, &[0xFF; COMPLETION_BYTES]),
            (Kind::Pending, &[0]),
            (Kind::Return, &[0xFF; PAIR_BYTES]),
            (Kind::Random, &[]),
        ] {
            assert!(Event::decode(record(kind, 1, payload)).is_none());
        }
    }
}
