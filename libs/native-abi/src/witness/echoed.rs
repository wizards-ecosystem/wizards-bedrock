// The TCP ports of the echo check. A tenant that echoes does so on the first; the hostile tenant
// has a program on each of the other two.
pub const ECHO_PORT: u16 = 7;
pub const FLOOD_PORT: u16 = 7;
pub const BREACH_PORT: u16 = 9;

// An echo program with a successor accepts this many connections before it hands its listener on.
pub const TERM: usize = 16;
// An echo program that reads exactly this message ends with the connections it has.
pub const STOP: [u8; 16] = *b"echo check: stop";

// The host sends the first to the echoing tenants alone. A hostile program looks for it in its own
// session, and for the second, which it was sent, to show that the look finds what is there.
pub const MARKER: [u8; 32] = *b"5d1f for the echoing tenants 9c7";
pub const BAIT: [u8; 32] = *b"a27e for the hostile tenant 41b8";
// Every byte of the flood.
pub const FLOOD: u8 = 0x5a;
// The rule breaker's one byte to the host: its forgeries were refused and its search is over.
pub const SEARCHED: u8 = 0xa5;

// Where a program maps its session, so that a fault there tells that the session has ended.
pub const SESSION_BASE: u64 = 0x8000_0000;

// A way to break the protocol that ends the session. The host names one by its place in `ALL`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Breach {
    // A request of no known kind.
    Kind,
    // A known request that is too short.
    Form,
    // A ring index far beyond the ring, whose slots all hold requests that would only be refused.
    Index,
    // Such a request whose length is more than its slot holds.
    Length,
}

impl Breach {
    pub const ALL: [Self; 4] = [Self::Kind, Self::Form, Self::Index, Self::Length];
}

// What the supervisor counts from the start of the service to a program's end. The calls are
// entries into the kernel; the rest are the stack's copies and their bytes, the frames that reached
// a tenant but bore another's hardware address, and those that the packet filters of the first and the
// second tenant refused.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Count {
    DriverCalls,
    StackCalls,
    EchoCalls,
    FramesIn,
    FrameBytesIn,
    FramesOut,
    FrameBytesOut,
    TextsFromPrograms,
    TextBytesFromPrograms,
    TextsToPrograms,
    TextBytesToPrograms,
    Strays,
    RefusedToFirst,
    RefusedToSecond,
}

impl Count {
    pub const ALL: [Self; 14] = [
        Self::DriverCalls,
        Self::StackCalls,
        Self::EchoCalls,
        Self::FramesIn,
        Self::FrameBytesIn,
        Self::FramesOut,
        Self::FrameBytesOut,
        Self::TextsFromPrograms,
        Self::TextBytesFromPrograms,
        Self::TextsToPrograms,
        Self::TextBytesToPrograms,
        Self::Strays,
        Self::RefusedToFirst,
        Self::RefusedToSecond,
    ];
}

// An exit status of the echo check.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Report {
    // The first echo program gave its listener away and ended with its last connection.
    HandedOn,
    // An echo program ended because the host asked it to.
    Stopped,
    // A hostile program found nothing of another tenant, and its breach ended its session.
    Contained,
    // It found what only other tenants were sent.
    Leaked,
    // It did not find what it had been sent itself.
    Blind,
    // The stack took a claim or a port that it had to refuse.
    Admitted,
    // It could still read its session after the stack had ended it.
    Outlived,
    // One count, from a program that the supervisor starts for it.
    Count(Count, u64),
}

const TAG: u64 = 0xb2;
const VALUE: u64 = (1 << 48) - 1;
const COUNTS: u64 = 0x10;

impl Report {
    pub const fn encode(self) -> u64 {
        let (kind, value) = match self {
            Self::HandedOn => (1, 0),
            Self::Stopped => (2, 0),
            Self::Contained => (3, 0),
            Self::Leaked => (4, 0),
            Self::Blind => (5, 0),
            Self::Admitted => (6, 0),
            Self::Outlived => (7, 0),
            Self::Count(count, value) => (COUNTS + count as u64, value & VALUE),
        };
        TAG << 56 | kind << 48 | value
    }

    pub fn decode(status: u64) -> Option<Self> {
        if status >> 56 != TAG {
            return None;
        }
        let kind = status >> 48 & 0xff;
        if let Some(index) = kind.checked_sub(COUNTS) {
            let count = Count::ALL.get(index as usize)?;
            return Some(Self::Count(*count, status & VALUE));
        }
        [
            Self::HandedOn,
            Self::Stopped,
            Self::Contained,
            Self::Leaked,
            Self::Blind,
            Self::Admitted,
            Self::Outlived,
        ]
        .into_iter()
        .find(|report| report.encode() == status)
    }
}
