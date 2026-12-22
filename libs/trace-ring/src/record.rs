use core::fmt;

pub const WORDS: usize = 4;

pub const BYTES: usize = WORDS * size_of::<u64>();

pub type Words = [u64; WORDS];

// The word that holds the time.
pub const TIME: usize = 1;

// The world and thread of a processor that runs no thread yet.
pub const NOBODY: (u16, u32) = (u16::MAX, u32::MAX);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    Switch = 1,
    Call = 2,
    Fault = 3,
    Interrupt = 4,
    WorldCreated = 5,
    WorldKilled = 6,
    WorldEnded = 7,
    ProcessStarted = 8,
    ProcessEnded = 9,
    SlowFlush = 10,
}

impl Kind {
    const fn decode(code: u8) -> Option<Self> {
        Some(match code {
            1 => Self::Switch,
            2 => Self::Call,
            3 => Self::Fault,
            4 => Self::Interrupt,
            5 => Self::WorldCreated,
            6 => Self::WorldKilled,
            7 => Self::WorldEnded,
            8 => Self::ProcessStarted,
            9 => Self::ProcessEnded,
            10 => Self::SlowFlush,
            _ => return None,
        })
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Switch => "switch",
            Self::Call => "call",
            Self::Fault => "fault",
            Self::Interrupt => "interrupt",
            Self::WorldCreated => "world-created",
            Self::WorldKilled => "world-killed",
            Self::WorldEnded => "world-ended",
            Self::ProcessStarted => "process-started",
            Self::ProcessEnded => "process-ended",
            Self::SlowFlush => "slow-flush",
        }
    }
}

// `time` is the writer's counter in a ring and nanoseconds once the kernel hands the record out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Record {
    pub kind: Kind,
    pub processor: u8,
    pub world: u16,
    pub thread: u32,
    pub time: u64,
    pub first: u64,
    pub second: u64,
}

impl Record {
    pub fn to_words(self) -> Words {
        let who = u64::from(self.kind as u8)
            | u64::from(self.processor) << 8
            | u64::from(self.world) << 16
            | u64::from(self.thread) << 32;
        [who, self.time, self.first, self.second]
    }

    // `None` for a kind this reader was not built for.
    pub fn from_words([who, time, first, second]: Words) -> Option<Self> {
        Some(Self {
            kind: Kind::decode(who as u8)?,
            processor: (who >> 8) as u8,
            world: (who >> 16) as u16,
            thread: (who >> 32) as u32,
            time,
            first,
            second,
        })
    }

    pub fn decode(bytes: &[u8; BYTES]) -> Option<Self> {
        let mut words = [0; WORDS];
        for (word, bytes) in words.iter_mut().zip(bytes.as_chunks::<8>().0) {
            *word = u64::from_le_bytes(*bytes);
        }
        Self::from_words(words)
    }
}

// Processor, seconds, world, thread, event and its two arguments. No field holds a `;`.
impl fmt::Display for Record {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let microseconds = self.time / 1_000;
        write!(
            formatter,
            "p{} {}.{:06} w{} t{} {} {:#x} {:#x}",
            self.processor,
            microseconds / 1_000_000,
            microseconds % 1_000_000,
            self.world,
            self.thread,
            self.kind.name(),
            self.first,
            self.second,
        )
    }
}
