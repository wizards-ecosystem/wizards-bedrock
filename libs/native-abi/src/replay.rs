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
        let [m0, m1, m2, m3, version, code, l0, l1, sequence @ ..] = *header;
        if [m0, m1, m2, m3] != MAGIC || version != VERSION {
            return Err(Fault::Malformed);
        }
        let kind = Kind::from_code(code).ok_or(Fault::Malformed)?;
        let sequence = NonZeroU64::new(u64::from_le_bytes(sequence)).ok_or(Fault::Malformed)?;
        let (payload, rest) = rest
            .split_at_checked(usize::from(u16::from_le_bytes([l0, l1])))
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

// What a clone starts from beside its snapshot.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Start {
    pub ring: u32,
    pub entry: u32,
    pub time_page: u32,
    pub identity: NonZeroU64,
    pub origin_ns: u64,
    pub key: [u8; 32],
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
    pub const BYTES: usize = 64;

    pub fn encode(&self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        bytes[..4].copy_from_slice(&self.ring.to_le_bytes());
        bytes[4..8].copy_from_slice(&self.entry.to_le_bytes());
        bytes[8..12].copy_from_slice(&self.time_page.to_le_bytes());
        bytes[16..24].copy_from_slice(&self.identity.get().to_le_bytes());
        bytes[24..32].copy_from_slice(&self.origin_ns.to_le_bytes());
        bytes[32..].copy_from_slice(&self.key);
        bytes
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let (versions, rest) = bytes.split_first_chunk::<16>()?;
        let (words, key) = rest.split_first_chunk::<16>()?;
        let versions = u128::from_le_bytes(*versions);
        let words = u128::from_le_bytes(*words);
        if versions >> 96 != 0 {
            return None;
        }
        Some(Self {
            ring: versions as u32,
            entry: (versions >> 32) as u32,
            time_page: (versions >> 64) as u32,
            identity: NonZeroU64::new(words as u64)?,
            origin_ns: (words >> 64) as u64,
            key: key.try_into().ok()?,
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

// A record of a recorded world, its payload checked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event<'a> {
    Start(Start),
    Time(u64),
    Completion(ring::Completion, &'a [u8]),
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
                if !is_inbound(inbound) {
                    return None;
                }
                Self::Completion(ring::Completion::decode(entry), inbound)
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

// The most one gate call appends between two waits. Each completion took one of the ring's
// completion slots, and only the submissions of this call draw random bytes.
pub const TURN_BYTES: usize = {
    let entry = HEADER_BYTES + COMPLETION_BYTES;
    let draw = entry + DATA_BYTES + DATA_BYTES.div_ceil(RANDOM_BYTES) * HEADER_BYTES;
    let read = entry + INBOUND_BYTES;
    let submissions = SUBMISSIONS as usize;
    let returned = HEADER_BYTES + PAIR_BYTES + INBOUND_BYTES;
    TIME_BYTES + submissions * draw + (COMPLETIONS as usize - submissions) * read + returned
};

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
            identity: NonZeroU64::MIN,
            origin_ns: 7_000_000,
            key: [0xA5; 32],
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
        for payload in [&[0; 63][..], &[0; 64], &[0xFF; 64], &[0; 65]] {
            assert!(Event::decode(record(Kind::Start, 1, payload)).is_none());
        }
        for (kind, payload) in [
            (Kind::Time, &[0; 7][..]),
            (Kind::Completion, &[0; COMPLETION_BYTES + 1]),
            (Kind::Return, &[0xFF; PAIR_BYTES]),
            (Kind::Random, &[]),
        ] {
            assert!(Event::decode(record(kind, 1, payload)).is_none());
        }
    }
}
