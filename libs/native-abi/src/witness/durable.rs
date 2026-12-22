// What the primary was doing when it was killed.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Loss {
    // The client waited, and the copied log did not hold all that it had sent.
    Unlogged,
    // The copied log held the whole request, and the gateway had no answer.
    Unanswered,
    // The gateway held the answer and had not released it.
    Unreleased,
    // The client was waiting for nothing.
    Idle,
}

impl Loss {
    pub const ALL: [Self; 4] = [
        Self::Unlogged,
        Self::Unanswered,
        Self::Unreleased,
        Self::Idle,
    ];
}

// An exit status of the durable world check. The server reports itself; the gateway names the first
// claim that did not hold, by its round, or else tells each result through a program that ends with
// it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Report {
    // 48 bits made from every request the server answered.
    Served(u64),
    Lost(Loss, u64),
    // The mean time in nanoseconds that a frame waited for the log to be copied, with a standby that
    // followed the copy and then with none.
    HotDelay(u64),
    WarmDelay(u64),
    // The client's connection ended.
    Reset(u32),
    // An answer, or the server's last state, is not what the requests make.
    WrongAnswer(u32),
    // The round outlived its time or outgrew its log.
    Stalled(u32),
    // An answer left the world before the log held its request.
    Uncommitted(u32),
    // A world of the round ended early, left its log or took it over at another record.
    Strayed(u32),
    // A replay of both halves of the log had another digest than the world that took over.
    DigestDiffers(u32),
    // No round lost the primary there.
    Unseen(Loss),
}

const TAG: u64 = 0xb3;
const VALUE: u64 = (1 << 48) - 1;
const LOSSES: u64 = 0x10;

impl Report {
    pub const fn encode(self) -> u64 {
        let (kind, value) = match self {
            Self::Served(state) => (1, state & VALUE),
            Self::HotDelay(mean) => (2, mean & VALUE),
            Self::WarmDelay(mean) => (3, mean & VALUE),
            Self::Reset(round) => (4, round as u64),
            Self::WrongAnswer(round) => (5, round as u64),
            Self::Stalled(round) => (6, round as u64),
            Self::Uncommitted(round) => (7, round as u64),
            Self::Strayed(round) => (8, round as u64),
            Self::DigestDiffers(round) => (9, round as u64),
            Self::Unseen(loss) => (10, loss as u64),
            Self::Lost(loss, rounds) => (LOSSES + loss as u64, rounds & VALUE),
        };
        TAG << 56 | kind << 48 | value
    }

    pub fn decode(status: u64) -> Option<Self> {
        if status >> 56 != TAG {
            return None;
        }
        let (value, round) = (status & VALUE, status as u32);
        Some(match status >> 48 & 0xff {
            1 => Self::Served(value),
            2 => Self::HotDelay(value),
            3 => Self::WarmDelay(value),
            4 => Self::Reset(round),
            5 => Self::WrongAnswer(round),
            6 => Self::Stalled(round),
            7 => Self::Uncommitted(round),
            8 => Self::Strayed(round),
            9 => Self::DigestDiffers(round),
            10 => Self::Unseen(*Loss::ALL.get(value as usize)?),
            kind => {
                let loss = Loss::ALL.get(kind.checked_sub(LOSSES)? as usize)?;
                Self::Lost(*loss, value)
            }
        })
    }
}
