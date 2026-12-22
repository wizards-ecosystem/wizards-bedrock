// How a standby keeps its copy of the world, drawn at each joining.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Standby {
    // It replays the log as it arrives.
    Replays,
    // It keeps the snapshot and the log, and replays them only when it takes over.
    Keeps,
}

// An exit status of a program that one of the two machines runs only to say this. Each says what
// happened and leaves the verdict to the host. The state the server ended with is its own exit
// status, `durable::Report::Served`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Report {
    // The arbiter gave this machine the term.
    Granted(u64),
    // Another machine holds this term, the newest, so this one has no world that may answer.
    Refused(u64),
    // As the holder of the term, it lets out only what its standby holds.
    Paired(u64),
    // As a standby in the term, it may claim the next one.
    Following(u64, Standby),
    // The first 48 bits of the world's digest at a checkpoint this machine captured or imported.
    Digest(u64),
    // The same of the last checkpoint, reached by this machine's replay of its own base and log.
    Replayed(u64),
    // Its copy of a checkpoint had another digest than the primary's.
    DigestDiffers,
    // A replay left its log at this check.
    Strayed(u64),
    // A program of the machine failed with this exit status.
    Broken(u64),
    // The same digest as `Digest`, at a checkpoint that a standby's replay of the log it receives
    // reached.
    Reached(u64),
}

const TAG: u64 = 0xb4;
const VALUE: u64 = (1 << 48) - 1;

impl Report {
    pub const fn encode(self) -> u64 {
        let (kind, value) = match self {
            Self::Granted(term) => (1, term),
            Self::Refused(term) => (2, term),
            Self::Paired(term) => (3, term),
            Self::Following(term, Standby::Replays) => (4, term),
            Self::Following(term, Standby::Keeps) => (5, term),
            Self::Digest(digest) => (6, digest),
            Self::Replayed(digest) => (7, digest),
            Self::DigestDiffers => (8, 0),
            Self::Strayed(check) => (9, check),
            Self::Broken(status) => (10, status),
            Self::Reached(digest) => (11, digest),
        };
        TAG << 56 | kind << 48 | value & VALUE
    }

    pub fn decode(status: u64) -> Option<Self> {
        if status >> 56 != TAG {
            return None;
        }
        let value = status & VALUE;
        Some(match status >> 48 & 0xff {
            1 => Self::Granted(value),
            2 => Self::Refused(value),
            3 => Self::Paired(value),
            4 => Self::Following(value, Standby::Replays),
            5 => Self::Following(value, Standby::Keeps),
            6 => Self::Digest(value),
            7 => Self::Replayed(value),
            8 if value == 0 => Self::DigestDiffers,
            9 => Self::Strayed(value),
            10 => Self::Broken(value),
            11 => Self::Reached(value),
            _ => return None,
        })
    }
}
