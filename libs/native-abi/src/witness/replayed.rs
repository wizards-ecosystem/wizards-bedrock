pub const REPLAYS: u32 = 100;
pub const ROUNDS: usize = 8;
// The checkpoints that the wandering program goes on from, and how often it runs: recorded, and
// replayed from its first snapshot, from one of each checkpoint and from three imported ones.
pub const STOPS: usize = 2;
pub const WANDERINGS: usize = 2 + STOPS + 3;
// How often the calling program asks its peer something, and how often it runs.
pub const CALLS: usize = 32;
pub const CALLINGS: usize = 2;
pub const MESSAGE_BYTES: usize = 8;
// What the recorded program asks the ring to echo, so its completion can be found in the log.
pub const ECHOED: u64 = 0x5EED_ECC0;

// An exit status of the replay check. A program reports itself; its supervisor names the first claim
// that did not hold.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Report {
    // 48 bits made from everything the program was told.
    Steady(u64),
    // The flaky program failed, with the first 48 bits it drew.
    Failing(u64),
    // The replay with this index reached the checkpoint in another state.
    DigestDiffers(u32),
    // The replay with this index left the log or ended otherwise.
    Strayed(u32),
    // A replay passed the altered record with this number.
    Accepted(u32),
    // A replay stopped, but not at the altered record with this number or for another reason.
    Misplaced(u32),
    // The replay with this index did not fail as its recording had.
    Mended(u32),
    Unfailing,
    // A replay given another drawn byte ended early or had the same digest.
    Unseen,
    // As `Steady`, from the program that goes on past its checkpoints.
    Wandered(u64),
    // The replay of the wandering program with this index reached another state or ending.
    Lost(u32),
    // A replay did not stop at an altered or a forged record that says its world goes on.
    Misled,
    // An imported snapshot is not the one that was exported.
    Foreign,
    // An increment is not much smaller than the whole snapshot.
    Swollen,
    // An altered increment, or one without its base, was imported.
    Forged,
    // As `Steady`, from the program that calls out of its world.
    Called(u64),
    // A replay that followed a log as it was written reached another state or ending.
    Behind,
}

const TAG: u64 = 0xb1;
const VALUE: u64 = (1 << 48) - 1;

impl Report {
    pub const fn encode(self) -> u64 {
        let (kind, value) = match self {
            Self::Steady(state) => (1, state & VALUE),
            Self::Failing(draw) => (2, draw & VALUE),
            Self::DigestDiffers(replay) => (3, replay as u64),
            Self::Strayed(replay) => (4, replay as u64),
            Self::Accepted(record) => (5, record as u64),
            Self::Misplaced(record) => (6, record as u64),
            Self::Mended(replay) => (7, replay as u64),
            Self::Unfailing => (8, 0),
            Self::Unseen => (9, 0),
            Self::Wandered(state) => (10, state & VALUE),
            Self::Lost(replay) => (11, replay as u64),
            Self::Misled => (12, 0),
            Self::Foreign => (13, 0),
            Self::Swollen => (14, 0),
            Self::Forged => (15, 0),
            Self::Called(state) => (16, state & VALUE),
            Self::Behind => (17, 0),
        };
        TAG << 56 | kind << 48 | value
    }

    pub const fn decode(status: u64) -> Option<Self> {
        if status >> 56 != TAG {
            return None;
        }
        let (value, index) = (status & VALUE, status as u32);
        Some(match (status >> 48) as u8 {
            1 => Self::Steady(value),
            2 => Self::Failing(value),
            3 => Self::DigestDiffers(index),
            4 => Self::Strayed(index),
            5 => Self::Accepted(index),
            6 => Self::Misplaced(index),
            7 => Self::Mended(index),
            8 => Self::Unfailing,
            9 => Self::Unseen,
            10 => Self::Wandered(value),
            11 => Self::Lost(index),
            12 => Self::Misled,
            13 => Self::Foreign,
            14 => Self::Swollen,
            15 => Self::Forged,
            16 => Self::Called(value),
            17 => Self::Behind,
            _ => return None,
        })
    }
}
