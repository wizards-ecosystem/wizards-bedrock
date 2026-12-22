pub const VERSION: u32 = 1;

pub const BYTES: usize = 80;

pub mod offset {
    pub const VERSION: usize = 0;
    pub const FLAGS: usize = 4;
    pub const CALLS: usize = 8;
    pub const FAULTS: usize = 16;
    pub const INTERRUPTS: usize = 24;
    pub const OPERATIONS: usize = 32;
    pub const MESSAGES_SENT: usize = 40;
    pub const MESSAGES_RECEIVED: usize = 48;
    pub const BYTES_SENT: usize = 56;
    pub const BYTES_RECEIVED: usize = 64;
    pub const THREADS: usize = 72;
    pub const PROCESSES: usize = 76;
}

pub mod flags {
    // The interrupt count is present; without it the field is zero.
    pub const INTERRUPTS: u32 = 1;
}

// What `WorldMetrics` writes. The `u64` counts start at zero with the world and only rise.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Metrics {
    pub calls: u64,
    pub faults: u64,
    pub interrupts: Option<u64>,
    pub operations: u64,
    pub messages_sent: u64,
    pub messages_received: u64,
    pub bytes_sent: u64,
    pub bytes_received: u64,
    pub threads: u32,
    pub processes: u32,
}

impl Metrics {
    pub fn encode(self) -> [u8; BYTES] {
        let mut bytes = [0; BYTES];
        let present = if self.interrupts.is_some() {
            flags::INTERRUPTS
        } else {
            0
        };
        for (at, value) in [
            (offset::VERSION, VERSION),
            (offset::FLAGS, present),
            (offset::THREADS, self.threads),
            (offset::PROCESSES, self.processes),
        ] {
            bytes[at..at + 4].copy_from_slice(&value.to_le_bytes());
        }
        for (at, value) in [
            (offset::CALLS, self.calls),
            (offset::FAULTS, self.faults),
            (offset::INTERRUPTS, self.interrupts.unwrap_or(0)),
            (offset::OPERATIONS, self.operations),
            (offset::MESSAGES_SENT, self.messages_sent),
            (offset::MESSAGES_RECEIVED, self.messages_received),
            (offset::BYTES_SENT, self.bytes_sent),
            (offset::BYTES_RECEIVED, self.bytes_received),
        ] {
            bytes[at..at + 8].copy_from_slice(&value.to_le_bytes());
        }
        bytes
    }

    // `None` for a version this reader was not built for.
    pub fn decode(bytes: &[u8; BYTES]) -> Option<Self> {
        let half = |at: usize| {
            u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
        };
        let word = |at: usize| u64::from(half(at)) | u64::from(half(at + 4)) << 32;
        (half(offset::VERSION) == VERSION).then(|| Self {
            calls: word(offset::CALLS),
            faults: word(offset::FAULTS),
            interrupts: (half(offset::FLAGS) & flags::INTERRUPTS != 0)
                .then(|| word(offset::INTERRUPTS)),
            operations: word(offset::OPERATIONS),
            messages_sent: word(offset::MESSAGES_SENT),
            messages_received: word(offset::MESSAGES_RECEIVED),
            bytes_sent: word(offset::BYTES_SENT),
            bytes_received: word(offset::BYTES_RECEIVED),
            threads: half(offset::THREADS),
            processes: half(offset::PROCESSES),
        })
    }
}
