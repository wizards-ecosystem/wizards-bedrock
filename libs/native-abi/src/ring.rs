use crate::PAGE_BYTES;

// Bumped whenever a reader-visible layout changes.
pub const VERSION: u32 = 8;

// One page; buffer 0, the data page, is a second page mapped on its own.
pub const BYTES: usize = PAGE_BYTES;

pub const ENTRIES_AT: usize = 64;

pub const COMPLETIONS_AT: usize = ENTRIES_AT + SUBMISSIONS as usize * SUBMISSION_BYTES;

pub const DATA_BYTES: usize = PAGE_BYTES;

pub const SUBMISSION_BYTES: usize = 64;

pub const COMPLETION_BYTES: usize = 32;

pub const SUBMISSIONS: u32 = 8;

pub const COMPLETIONS: u32 = 16;

pub mod header {
    pub const VERSION: usize = 0;
    pub const SUBMISSIONS: usize = 4;
    pub const COMPLETIONS: usize = 8;
    pub const SUBMISSION_HEAD: usize = 16;
    pub const SUBMISSION_TAIL: usize = 20;
    pub const COMPLETION_HEAD: usize = 24;
    pub const COMPLETION_TAIL: usize = 28;
    pub const REKEY: usize = 32;
}

mod submission {
    pub(super) const OPCODE: usize = 0;
    pub(super) const TOKEN: usize = 4;
    pub(super) const HANDLE: usize = 8;
    pub(super) const SECOND: usize = 16;
    pub(super) const OFFSET: usize = 24;
    pub(super) const ARGUMENT: usize = 32;
    pub(super) const LENGTH: usize = 40;
    pub(super) const BUFFER: usize = 44;
    pub(super) const AT: usize = 48;
    pub(super) const FLAGS: usize = 56;
}

mod completion {
    pub(super) const TOKEN: usize = 0;
    pub(super) const STATUS: usize = 4;
    pub(super) const VALUE: usize = 8;
    pub(super) const EXTRA: usize = 16;
}

pub mod status {
    pub const OK: u32 = 0;
    pub const UNKNOWN_OPCODE: u32 = 1;
    pub const NO_HANDLE_SLOT: u32 = 2;
    pub const BAD_HANDLE: u32 = 3;
    pub const DENIED: u32 = 4;
    pub const CANCELLED: u32 = 5;
    pub const NOT_FOUND: u32 = 6;
    pub const NO_ROOM: u32 = 7;
    pub const BAD_BUFFER: u32 = 8;
    pub const NO_ENTRY: u32 = 9;
    pub const BAD_PATH: u32 = 10;
    pub const UNAVAILABLE: u32 = 11;
    pub const IO: u32 = 12;
    // The caller's arena cannot cover the frames the operation needs.
    pub const NO_MEMORY: u32 = 13;
    pub const BUSY: u32 = 14;
    pub const NO_QUOTA: u32 = 15;
    // The range is taken, or no gap fits a placement.
    pub const NO_ADDRESS: u32 = 16;
    // The object or its world is gone or dying.
    pub const DEAD: u32 = 17;
    // The inbox has no room for the message.
    pub const FULL: u32 = 18;
    pub const PEER_CLOSED: u32 = 19;
    // The reply right was dropped, or its holder died, after the server received the call.
    pub const ABANDONED: u32 = 20;
    pub const TIMED_OUT: u32 = 21;
    // The head message exceeds the declared capacity and stays; value and extra give its size.
    pub const TOO_SMALL: u32 = 22;
    // A world limit or a fixed per-object limit.
    pub const LIMIT: u32 = 23;
}

// Submission flag bits, by the opcode that reads them.
pub mod flags {
    // `MemoryCreate`: the object may be duplicated and shared, and is never sealed.
    pub const SHAREABLE: u64 = 1 << 0;
    pub const BLOCK_QUEUE: u64 = 1 << 1;
    pub const NETWORK_QUEUE: u64 = 1 << 2;
    pub const NVME_QUEUE: u64 = 1 << 4;
    pub const E1000E_QUEUE: u64 = 1 << 3;
    pub const BLOCK_WRITE: u64 = 1 << 0;
    // `MemorySeal`: sealed read-only, or executable against the code quota in `second`.
    pub const SEAL_READ: u64 = 1 << 0;
    pub const SEAL_EXECUTE: u64 = 1 << 1;
    // `Reserve`: the alignment as log2 pages, at most this.
    pub const RESERVE_ALIGNMENT: u64 = 9;
    // `Map`: the mapping is writable, or executable; never both.
    pub const MAP_WRITE: u64 = 1 << 0;
    pub const MAP_EXECUTE: u64 = 1 << 1;
    pub const MAP_PRIVATE_WRITE: u64 = 1 << 2;
    pub const DIRECTORY_RESUME: u64 = 1;
    // WorldInspect reports subtree CPU nanoseconds and file reads in 512-byte units.
    pub const WORLD_SERVICE: u64 = 1;
    // `ThreadCreate` takes the bound NVMe generation in `handle` and its shard in `length`.
    pub const NVME_SHARD: u64 = 2;
    // `WorldRecord`: run the log in `argument` again instead of writing one.
    pub const REPLAY: u64 = 1;
    // The card of a network queue: for `ThreadCreate`, whose `handle` is the queue, and
    // `NetworkQueueOpen`.
    pub const NETWORK_SHARD: u64 = 1;
    pub const E1000E_SHARD: u64 = 1 << 2;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Opcode {
    Echo,
    Uptime,
    Duplicate,
    Timer,
    Cancel,
    OpenAt,
    Read,
    Random,
    Close,
    BufferRegister,
    MemoryCreate,
    MemoryCopy,
    MemorySeal,
    SpaceCreate,
    Reserve,
    Map,
    Unmap,
    WorldCreate,
    WorldKill,
    WorldFreeze,
    WorldResume,
    WorldSnapshot,
    WorldClone,
    WorldProcess,
    WorldSave,
    WorldLoad,
    WorldDiff,
    GuestCreate,
    DeviceGrant,
    DeviceMessage,
    WorldInspect,
    ProcessSpawn,
    Wait,
    ThreadCreate,
    ChannelCreate,
    ChannelWrite,
    ChannelRead,
    ChannelCall,
    Reply,
    ReadDirectory,
    WriteConsole,
    ReadInput,
    VirtioBlockAttach,
    VirtioBlockQueue,
    VirtioBlockNotify,
    VirtioBlockInterrupt,
    VirtioNetworkAttach,
    VirtioNetworkQueue,
    NvmeAttach,
    E1000eAttach,
    E1000eQueue,
    ImageOpen,
    ImageRead,
    NetworkQueueOpen,
    NetworkInterrupt,
    EventOpen,
    EventRead,
    ExtensionLoad,
    ExtensionAttach,
    LogTakeOver,
    WorldRecord,
    LogAdvance,
    WorldDigest,
    WorldMetrics,
    TraceRead,
    WorldExport,
    WorldImport,
    Unknown(u32),
}

impl Opcode {
    const fn decode(value: u32) -> Self {
        match value {
            1 => Self::Echo,
            2 => Self::Uptime,
            3 => Self::Duplicate,
            4 => Self::Timer,
            5 => Self::Cancel,
            6 => Self::OpenAt,
            7 => Self::Read,
            8 => Self::Random,
            9 => Self::Close,
            10 => Self::BufferRegister,
            11 => Self::MemoryCreate,
            12 => Self::MemoryCopy,
            13 => Self::MemorySeal,
            14 => Self::SpaceCreate,
            15 => Self::Reserve,
            16 => Self::Map,
            17 => Self::Unmap,
            18 => Self::WorldCreate,
            19 => Self::WorldKill,
            20 => Self::WorldInspect,
            21 => Self::ProcessSpawn,
            22 => Self::Wait,
            23 => Self::ThreadCreate,
            24 => Self::ChannelCreate,
            25 => Self::ChannelWrite,
            26 => Self::ChannelRead,
            27 => Self::ChannelCall,
            28 => Self::Reply,
            29 => Self::ReadDirectory,
            30 => Self::WriteConsole,
            31 => Self::ReadInput,
            32 => Self::VirtioBlockAttach,
            33 => Self::VirtioBlockQueue,
            34 => Self::VirtioBlockNotify,
            35 => Self::VirtioBlockInterrupt,
            36 => Self::VirtioNetworkAttach,
            37 => Self::VirtioNetworkQueue,
            40 => Self::NvmeAttach,
            45 => Self::E1000eAttach,
            46 => Self::E1000eQueue,
            47 => Self::ImageOpen,
            48 => Self::ImageRead,
            49 => Self::WorldFreeze,
            50 => Self::WorldResume,
            51 => Self::WorldSnapshot,
            52 => Self::WorldClone,
            53 => Self::WorldProcess,
            54 => Self::WorldSave,
            55 => Self::WorldLoad,
            56 => Self::WorldDiff,
            57 => Self::GuestCreate,
            58 => Self::DeviceGrant,
            59 => Self::DeviceMessage,
            60 => Self::NetworkQueueOpen,
            61 => Self::NetworkInterrupt,
            62 => Self::EventOpen,
            63 => Self::EventRead,
            64 => Self::ExtensionLoad,
            65 => Self::ExtensionAttach,
            66 => Self::LogTakeOver,
            67 => Self::WorldRecord,
            68 => Self::LogAdvance,
            69 => Self::WorldDigest,
            70 => Self::WorldMetrics,
            71 => Self::TraceRead,
            72 => Self::WorldExport,
            73 => Self::WorldImport,
            other => Self::Unknown(other),
        }
    }

    pub const fn number(self) -> u32 {
        match self {
            Self::Echo => 1,
            Self::Uptime => 2,
            Self::Duplicate => 3,
            Self::Timer => 4,
            Self::Cancel => 5,
            Self::OpenAt => 6,
            Self::Read => 7,
            Self::Random => 8,
            Self::Close => 9,
            Self::BufferRegister => 10,
            Self::MemoryCreate => 11,
            Self::MemoryCopy => 12,
            Self::MemorySeal => 13,
            Self::SpaceCreate => 14,
            Self::Reserve => 15,
            Self::Map => 16,
            Self::Unmap => 17,
            Self::WorldCreate => 18,
            Self::WorldKill => 19,
            Self::WorldInspect => 20,
            Self::ProcessSpawn => 21,
            Self::Wait => 22,
            Self::ThreadCreate => 23,
            Self::ChannelCreate => 24,
            Self::ChannelWrite => 25,
            Self::ChannelRead => 26,
            Self::ChannelCall => 27,
            Self::Reply => 28,
            Self::ReadDirectory => 29,
            Self::WriteConsole => 30,
            Self::ReadInput => 31,
            Self::VirtioBlockAttach => 32,
            Self::VirtioBlockQueue => 33,
            Self::VirtioBlockNotify => 34,
            Self::VirtioBlockInterrupt => 35,
            Self::VirtioNetworkAttach => 36,
            Self::VirtioNetworkQueue => 37,
            Self::NvmeAttach => 40,
            Self::E1000eAttach => 45,
            Self::E1000eQueue => 46,
            Self::ImageOpen => 47,
            Self::ImageRead => 48,
            Self::WorldFreeze => 49,
            Self::WorldResume => 50,
            Self::WorldSnapshot => 51,
            Self::WorldClone => 52,
            Self::WorldProcess => 53,
            Self::WorldSave => 54,
            Self::WorldLoad => 55,
            Self::WorldDiff => 56,
            Self::GuestCreate => 57,
            Self::DeviceGrant => 58,
            Self::DeviceMessage => 59,
            Self::NetworkQueueOpen => 60,
            Self::NetworkInterrupt => 61,
            Self::EventOpen => 62,
            Self::EventRead => 63,
            Self::ExtensionLoad => 64,
            Self::ExtensionAttach => 65,
            Self::LogTakeOver => 66,
            Self::WorldRecord => 67,
            Self::LogAdvance => 68,
            Self::WorldDigest => 69,
            Self::WorldMetrics => 70,
            Self::TraceRead => 71,
            Self::WorldExport => 72,
            Self::WorldImport => 73,
            Self::Unknown(other) => other,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Submission {
    pub opcode: Opcode,
    pub token: u32,
    pub handle: u64,
    pub second: u64,
    pub offset: u64,
    pub argument: u64,
    pub length: u32,
    pub buffer: u32,
    pub at: u64,
    pub flags: u64,
}

impl Submission {
    pub const fn about(opcode: Opcode, token: u32, handle: u64, argument: u64) -> Self {
        Self {
            opcode,
            token,
            handle,
            second: 0,
            offset: 0,
            argument,
            length: 0,
            buffer: 0,
            at: 0,
            flags: 0,
        }
    }

    pub const fn simple(opcode: Opcode, token: u32, argument: u64) -> Self {
        Self::about(opcode, token, 0, argument)
    }

    // A range of a registered buffer: `buffer` is its index, `at` the byte offset in it.
    #[must_use]
    pub const fn bytes(self, buffer: u32, at: u64, length: u32) -> Self {
        Self {
            buffer,
            at,
            length,
            ..self
        }
    }

    #[must_use]
    pub const fn offset(self, offset: u64) -> Self {
        Self { offset, ..self }
    }

    pub const fn decode(bytes: &[u8; SUBMISSION_BYTES]) -> Self {
        Self {
            opcode: Opcode::decode(read_u32(bytes, submission::OPCODE)),
            token: read_u32(bytes, submission::TOKEN),
            handle: read_u64(bytes, submission::HANDLE),
            second: read_u64(bytes, submission::SECOND),
            offset: read_u64(bytes, submission::OFFSET),
            argument: read_u64(bytes, submission::ARGUMENT),
            length: read_u32(bytes, submission::LENGTH),
            buffer: read_u32(bytes, submission::BUFFER),
            at: read_u64(bytes, submission::AT),
            flags: read_u64(bytes, submission::FLAGS),
        }
    }

    pub fn encode(self) -> [u8; SUBMISSION_BYTES] {
        let mut bytes = [0u8; SUBMISSION_BYTES];
        write(
            &mut bytes,
            submission::OPCODE,
            &self.opcode.number().to_le_bytes(),
        );
        write(&mut bytes, submission::TOKEN, &self.token.to_le_bytes());
        write(&mut bytes, submission::HANDLE, &self.handle.to_le_bytes());
        write(&mut bytes, submission::SECOND, &self.second.to_le_bytes());
        write(&mut bytes, submission::OFFSET, &self.offset.to_le_bytes());
        write(
            &mut bytes,
            submission::ARGUMENT,
            &self.argument.to_le_bytes(),
        );
        write(&mut bytes, submission::LENGTH, &self.length.to_le_bytes());
        write(&mut bytes, submission::BUFFER, &self.buffer.to_le_bytes());
        write(&mut bytes, submission::AT, &self.at.to_le_bytes());
        write(&mut bytes, submission::FLAGS, &self.flags.to_le_bytes());
        bytes
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Completion {
    pub token: u32,
    pub status: u32,
    pub value: u64,
    pub extra: u64,
}

impl Completion {
    pub const fn decode(bytes: &[u8; COMPLETION_BYTES]) -> Self {
        Self {
            token: read_u32(bytes, completion::TOKEN),
            status: read_u32(bytes, completion::STATUS),
            value: read_u64(bytes, completion::VALUE),
            extra: read_u64(bytes, completion::EXTRA),
        }
    }

    pub fn encode(self) -> [u8; COMPLETION_BYTES] {
        let mut bytes = [0u8; COMPLETION_BYTES];
        write(&mut bytes, completion::TOKEN, &self.token.to_le_bytes());
        write(&mut bytes, completion::STATUS, &self.status.to_le_bytes());
        write(&mut bytes, completion::VALUE, &self.value.to_le_bytes());
        write(&mut bytes, completion::EXTRA, &self.extra.to_le_bytes());
        bytes
    }
}

const fn read_u32(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]])
}

const fn read_u64(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes([
        bytes[at],
        bytes[at + 1],
        bytes[at + 2],
        bytes[at + 3],
        bytes[at + 4],
        bytes[at + 5],
        bytes[at + 6],
        bytes[at + 7],
    ])
}

fn write(bytes: &mut [u8], at: usize, field: &[u8]) {
    bytes[at..at + field.len()].copy_from_slice(field);
}
