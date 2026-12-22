use crate::geometry::Area;
use crate::{MESSAGE_BYTES, Malformed};

mod request {
    pub(super) const LISTEN: u16 = 1;
    pub(super) const ADOPT: u16 = 2;
    pub(super) const CLOSE: u16 = 3;
}

mod event {
    pub(super) const LISTENED: u16 = 1;
    pub(super) const ADOPTED: u16 = 2;
    pub(super) const CLOSED: u16 = 3;
}

pub const CLAIM_BYTES: usize = 24;
const EVENT_BYTES: usize = 8;
const _: () = assert!(
    CLAIM_BYTES <= MESSAGE_BYTES,
    "a claim is longer than a message"
);

// The right to one accepted connection, as a listener's endpoint carries it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Claim {
    pub index: u32,
    pub generation: u64,
    pub word: u64,
}

impl Claim {
    pub fn encode(self) -> [u8; CLAIM_BYTES] {
        encode(0, self.index, self.generation, self.word)
    }

    pub fn decode(bytes: &[u8; CLAIM_BYTES]) -> Result<Self, Malformed> {
        let (first, claim) = decode(bytes);
        (first == 0).then_some(claim).ok_or(Malformed)
    }
}

// Every request has the form of a claim, with a word before it. An unused field is zero.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Request {
    // The answer comes after the listener's endpoint, which goes to the session's channel.
    Listen { port: u16 },
    Adopt { area: Area, claim: Claim },
    // Ends the connection once what was sent before it has gone. The area is free at the answer.
    Close { area: Area },
}

impl Request {
    pub fn encode(self) -> (u16, [u8; CLAIM_BYTES]) {
        match self {
            Self::Listen { port } => (request::LISTEN, encode(u32::from(port), 0, 0, 0)),
            Self::Adopt { area, claim } => (
                request::ADOPT,
                encode(word(area), claim.index, claim.generation, claim.word),
            ),
            Self::Close { area } => (request::CLOSE, encode(word(area), 0, 0, 0)),
        }
    }

    pub fn decode(kind: u16, bytes: &[u8]) -> Result<Self, Malformed> {
        const NONE: Claim = Claim {
            index: 0,
            generation: 0,
            word: 0,
        };
        let (first, claim) = decode(bytes.try_into().map_err(|_| Malformed)?);
        match kind {
            request::LISTEN if claim == NONE => Ok(Self::Listen {
                port: u16::try_from(first).map_err(|_| Malformed)?,
            }),
            request::ADOPT => Ok(Self::Adopt {
                area: area(first)?,
                claim,
            }),
            request::CLOSE if claim == NONE => Ok(Self::Close { area: area(first)? }),
            _ => Err(Malformed),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    // Port zero, or one that another listener has.
    Port,
    // The stack has no room for one more.
    Full,
    // The claim names no connection that waits for this program's tenant.
    Claim,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    Listened(Result<(), Refusal>),
    Adopted(Result<(), Refusal>),
    Closed { area: Area },
}

impl Event {
    pub fn encode(self) -> (u16, [u8; EVENT_BYTES]) {
        let (kind, first, second) = match self {
            Self::Listened(result) => (event::LISTENED, 0, code(result)),
            Self::Adopted(result) => (event::ADOPTED, 0, code(result)),
            Self::Closed { area } => (event::CLOSED, word(area), 0),
        };
        let mut bytes = [0; EVENT_BYTES];
        bytes[..4].copy_from_slice(&first.to_le_bytes());
        bytes[4..].copy_from_slice(&second.to_le_bytes());
        (kind, bytes)
    }

    pub fn decode(kind: u16, bytes: &[u8]) -> Result<Self, Malformed> {
        let [a, b, c, d, e, f, g, h] =
            *<&[u8; EVENT_BYTES]>::try_from(bytes).map_err(|_| Malformed)?;
        let first = u32::from_le_bytes([a, b, c, d]);
        let second = u32::from_le_bytes([e, f, g, h]);
        match (kind, first, second) {
            (event::LISTENED, 0, code) => Ok(Self::Listened(result(code)?)),
            (event::ADOPTED, 0, code) => Ok(Self::Adopted(result(code)?)),
            (event::CLOSED, index, 0) => Ok(Self::Closed { area: area(index)? }),
            _ => Err(Malformed),
        }
    }
}

// The kinds of the messages in an area's two rings. Only bytes have a length.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Text {
    Bytes,
    // No byte follows from this side.
    Finish,
    // From the stack alone: the connection broke.
    Broken,
}

impl Text {
    pub const fn encode(self) -> u16 {
        match self {
            Self::Bytes => 1,
            Self::Finish => 2,
            Self::Broken => 3,
        }
    }

    pub const fn decode(kind: u16, length: usize) -> Result<Self, Malformed> {
        match (kind, length) {
            (1, _) => Ok(Self::Bytes),
            (2, 0) => Ok(Self::Finish),
            (3, 0) => Ok(Self::Broken),
            _ => Err(Malformed),
        }
    }
}

fn encode(first: u32, index: u32, generation: u64, word: u64) -> [u8; CLAIM_BYTES] {
    let mut bytes = [0; CLAIM_BYTES];
    bytes[..4].copy_from_slice(&first.to_le_bytes());
    bytes[4..8].copy_from_slice(&index.to_le_bytes());
    bytes[8..16].copy_from_slice(&generation.to_le_bytes());
    bytes[16..].copy_from_slice(&word.to_le_bytes());
    bytes
}

fn decode(bytes: &[u8; CLAIM_BYTES]) -> (u32, Claim) {
    let half =
        |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let whole = |at: usize| u64::from(half(at)) | u64::from(half(at + 4)) << u32::BITS;
    let claim = Claim {
        index: half(4),
        generation: whole(8),
        word: whole(16),
    };
    (half(0), claim)
}

const fn word(area: Area) -> u32 {
    area.index() as u32
}

fn area(word: u32) -> Result<Area, Malformed> {
    usize::try_from(word)
        .ok()
        .and_then(Area::new)
        .ok_or(Malformed)
}

const fn code(result: Result<(), Refusal>) -> u32 {
    match result {
        Ok(()) => 0,
        Err(Refusal::Port) => 1,
        Err(Refusal::Full) => 2,
        Err(Refusal::Claim) => 3,
    }
}

const fn result(code: u32) -> Result<Result<(), Refusal>, Malformed> {
    match code {
        0 => Ok(Ok(())),
        1 => Ok(Err(Refusal::Port)),
        2 => Ok(Err(Refusal::Full)),
        3 => Ok(Err(Refusal::Claim)),
        _ => Err(Malformed),
    }
}
