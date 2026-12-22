use crate::{Acknowledgement, Ask, Grant, Identity, Pairing};

// Bumped whenever a layout changes. Integers are little endian.
const VERSION: u8 = 1;

const MAGIC: [u8; 4] = *b"WZTA";
const ASK: u8 = 1;
const GRANT: u8 = 2;
pub const DATAGRAM_BYTES: usize = 32;

impl Ask {
    pub fn encode(self) -> [u8; DATAGRAM_BYTES] {
        datagram(ASK, self.term, self.asker)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        let (term, asker) = read_datagram(ASK, bytes).ok_or(Malformed)?;
        Ok(Self { term, asker })
    }
}

impl Grant {
    pub fn encode(self) -> [u8; DATAGRAM_BYTES] {
        datagram(GRANT, self.term, self.holder)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, Malformed> {
        match read_datagram(GRANT, bytes) {
            Some((term, holder)) if term != 0 => Ok(Self { term, holder }),
            _ => Err(Malformed),
        }
    }
}

fn datagram(kind: u8, term: u64, identity: Identity) -> [u8; DATAGRAM_BYTES] {
    let mut bytes = [0; DATAGRAM_BYTES];
    bytes[..4].copy_from_slice(&MAGIC);
    bytes[4] = VERSION;
    bytes[5] = kind;
    bytes[8..16].copy_from_slice(&term.to_le_bytes());
    bytes[16..].copy_from_slice(&identity.0);
    bytes
}

fn read_datagram(kind: u8, bytes: &[u8]) -> Option<(u64, Identity)> {
    let mut reader = Reader(bytes);
    if reader.take()? != MAGIC || reader.take()? != [VERSION, kind, 0, 0] {
        return None;
    }
    let term = reader.word()?;
    let identity = Identity(reader.take()?);
    reader.is_empty().then_some((term, identity))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Malformed;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Fault {
    // The stream ends inside this message.
    Short,
    Malformed,
}

const HEADER_BYTES: usize = 8;
const PART_HEADER_BYTES: usize = 64;
// The most bytes of a snapshot or a log that one message carries.
pub const CHUNK_BYTES: usize = 16 << 10;
// The longest message, so a buffer of this size always holds the next one whole.
pub const MESSAGE_BYTES: usize = HEADER_BYTES + PART_HEADER_BYTES + CHUNK_BYTES;

mod kind {
    pub(super) const HELLO: u8 = 1;
    pub(super) const ALIVE: u8 = 2;
    pub(super) const SNAPSHOT: u8 = 3;
    pub(super) const LOG: u8 = 4;
    pub(super) const ACKNOWLEDGEMENT: u8 = 5;
    pub(super) const PAIRING: u8 = 6;
    pub(super) const DIGEST: u8 = 7;
}

// A snapshot and a log hold a world's key, so these bytes never print.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct Secret<'a>(pub &'a [u8]);

// Some bytes of the stream of one exported snapshot, which is `total` bytes long.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Part<'a> {
    pub term: u64,
    pub snapshot: [u8; 16],
    // The snapshot this one is an increment over.
    pub base: Option<[u8; 16]>,
    // Where the log's `Start` record that names this snapshot begins.
    pub position: u64,
    pub total: u64,
    pub offset: u64,
    pub bytes: Secret<'a>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Message<'a> {
    // The first message of the one that joins.
    Hello(Identity),
    // The primary's answer to it, and its sign of life. A standby's is its acknowledgement.
    Alive(Grant),
    Snapshot(Part<'a>),
    // These bytes begin at `position` and may end inside a record.
    Log {
        term: u64,
        position: u64,
        bytes: Secret<'a>,
    },
    Acknowledgement(Acknowledgement),
    Pairing(Pairing),
    // The world's digest at the checkpoint whose `Start` record begins at `position`.
    Digest {
        term: u64,
        position: u64,
        digest: [u8; 32],
    },
}

impl<'a> Message<'a> {
    // The length of the message in `out`. Refuses one that `prefix` would refuse, or no room.
    pub fn encode(self, out: &mut [u8]) -> Option<usize> {
        if !self.is_valid() {
            return None;
        }
        let (header, payload) = out.split_first_chunk_mut::<HEADER_BYTES>()?;
        let mut writer = Writer {
            out: payload,
            length: 0,
        };
        let kind = match self {
            Self::Hello(identity) => {
                writer.put(&identity.0)?;
                kind::HELLO
            }
            Self::Alive(grant) => {
                writer.word(grant.term)?;
                writer.put(&grant.holder.0)?;
                kind::ALIVE
            }
            Self::Snapshot(part) => {
                writer.word(part.term)?;
                writer.put(&part.snapshot)?;
                writer.put(&part.base.unwrap_or(NONE))?;
                writer.word(part.position)?;
                writer.word(part.total)?;
                writer.word(part.offset)?;
                writer.put(part.bytes.0)?;
                kind::SNAPSHOT
            }
            Self::Log {
                term,
                position,
                bytes,
            } => {
                writer.word(term)?;
                writer.word(position)?;
                writer.put(bytes.0)?;
                kind::LOG
            }
            Self::Acknowledgement(message) => {
                writer.word(message.term)?;
                writer.put(&message.standby.0)?;
                writer.word(message.held)?;
                kind::ACKNOWLEDGEMENT
            }
            Self::Pairing(message) => {
                writer.word(message.term)?;
                writer.put(&message.standby.0)?;
                writer.word(message.floor)?;
                kind::PAIRING
            }
            Self::Digest {
                term,
                position,
                digest,
            } => {
                writer.word(term)?;
                writer.word(position)?;
                writer.put(&digest)?;
                kind::DIGEST
            }
        };
        let length = writer.length;
        let [l0, l1, l2, l3] = u32::try_from(length).ok()?.to_le_bytes();
        *header = [VERSION, kind, 0, 0, l0, l1, l2, l3];
        Some(HEADER_BYTES + length)
    }

    // The first message of a stream and the bytes after it.
    pub fn prefix(bytes: &'a [u8]) -> Result<(Self, &'a [u8]), Fault> {
        let (header, rest) = bytes
            .split_first_chunk::<HEADER_BYTES>()
            .ok_or(Fault::Short)?;
        let [VERSION, kind, 0, 0, length @ ..] = *header else {
            return Err(Fault::Malformed);
        };
        let length = usize::try_from(u32::from_le_bytes(length)).map_err(|_| Fault::Malformed)?;
        if length > MESSAGE_BYTES - HEADER_BYTES {
            return Err(Fault::Malformed);
        }
        let (payload, rest) = rest.split_at_checked(length).ok_or(Fault::Short)?;
        match Self::read(kind, Reader(payload)) {
            Some(message) if message.is_valid() => Ok((message, rest)),
            _ => Err(Fault::Malformed),
        }
    }

    fn read(kind: u8, mut reader: Reader<'a>) -> Option<Self> {
        let message = match kind {
            kind::HELLO => Self::Hello(Identity(reader.take()?)),
            kind::ALIVE => Self::Alive(Grant {
                term: reader.word()?,
                holder: Identity(reader.take()?),
            }),
            kind::SNAPSHOT => Self::Snapshot(Part {
                term: reader.word()?,
                snapshot: reader.take()?,
                base: match reader.take()? {
                    NONE => None,
                    base => Some(base),
                },
                position: reader.word()?,
                total: reader.word()?,
                offset: reader.word()?,
                bytes: reader.rest(),
            }),
            kind::LOG => Self::Log {
                term: reader.word()?,
                position: reader.word()?,
                bytes: reader.rest(),
            },
            kind::ACKNOWLEDGEMENT => Self::Acknowledgement(Acknowledgement {
                term: reader.word()?,
                standby: Identity(reader.take()?),
                held: reader.word()?,
            }),
            kind::PAIRING => Self::Pairing(Pairing {
                term: reader.word()?,
                standby: Identity(reader.take()?),
                floor: reader.word()?,
            }),
            kind::DIGEST => Self::Digest {
                term: reader.word()?,
                position: reader.word()?,
                digest: reader.take()?,
            },
            _ => return None,
        };
        reader.is_empty().then_some(message)
    }

    fn is_valid(self) -> bool {
        match self {
            Self::Hello(_) => true,
            Self::Alive(Grant { term, .. })
            | Self::Acknowledgement(Acknowledgement { term, .. })
            | Self::Pairing(Pairing { term, .. })
            | Self::Digest { term, .. } => term != 0,
            Self::Snapshot(part) => {
                part.term != 0
                    && part.snapshot != NONE
                    && part.base != Some(NONE)
                    && is_within(part.offset, part.bytes, part.total)
            }
            Self::Log {
                term,
                position,
                bytes,
            } => term != 0 && is_within(position, bytes, u64::MAX),
        }
    }
}

// The kernel's stream names no base this way too.
const NONE: [u8; 16] = [0; 16];

fn is_within(start: u64, bytes: Secret<'_>, limit: u64) -> bool {
    let length = bytes.0.len();
    length != 0
        && length <= CHUNK_BYTES
        && start
            .checked_add(length as u64)
            .is_some_and(|end| end <= limit)
}

struct Writer<'a> {
    out: &'a mut [u8],
    length: usize,
}

impl Writer<'_> {
    fn put(&mut self, bytes: &[u8]) -> Option<()> {
        let end = self.length.checked_add(bytes.len())?;
        self.out.get_mut(self.length..end)?.copy_from_slice(bytes);
        self.length = end;
        Some(())
    }

    fn word(&mut self, word: u64) -> Option<()> {
        self.put(&word.to_le_bytes())
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (first, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*first)
    }

    fn word(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take()?))
    }

    const fn rest(&mut self) -> Secret<'a> {
        let rest = self.0;
        self.0 = &[];
        Secret(rest)
    }

    const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}
