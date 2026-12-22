// Guest RAM starts at guest physical zero and has no hole.
pub const MAX_RAM: u64 = 64 << 30;
// The largest `GuestRead` or `GuestWrite`.
pub const COPY_BYTES: usize = 4096;

// The code segment selector at `GuestStart`; the data selector follows it in the same table.
pub const START_CODE: u16 = 0x10;
pub const START_DATA: u16 = 0x18;
pub const START_TABLE_LIMIT: u16 = 0x1f;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Width {
    Byte = 1,
    Word = 2,
    Long = 4,
}

impl Width {
    pub const fn from_bytes(bytes: u8) -> Option<Self> {
        Some(match bytes {
            1 => Self::Byte,
            2 => Self::Word,
            4 => Self::Long,
            _ => return None,
        })
    }
}

// The second argument of `GuestRun`.
#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Resume {
    // The answer to the `PortRead` the last run ended with, and only then.
    pub read: Option<u32>,
    // A vector to deliver; refused with `BUSY` unless the last exit was interruptible.
    pub interrupt: Option<u8>,
    // End the run with `Interruptible` as soon as the guest can take an interrupt.
    pub wants_window: bool,
}

const READ: u64 = 1 << 0;
const INTERRUPT: u64 = 1 << 1;
const WINDOW: u64 = 1 << 2;
const VECTOR_SHIFT: u32 = 8;
const VALUE_SHIFT: u32 = 32;

impl Resume {
    pub const fn encode(self) -> u64 {
        let mut word = 0;
        if let Some(value) = self.read {
            word |= READ | (value as u64) << VALUE_SHIFT;
        }
        if let Some(vector) = self.interrupt {
            word |= INTERRUPT | (vector as u64) << VECTOR_SHIFT;
        }
        if self.wants_window {
            word |= WINDOW;
        }
        word
    }

    pub const fn decode(word: u64) -> Self {
        Self {
            read: if word & READ != 0 {
                Some((word >> VALUE_SHIFT) as u32)
            } else {
                None
            },
            interrupt: if word & INTERRUPT != 0 {
                Some((word >> VECTOR_SHIFT) as u8)
            } else {
                None
            },
            wants_window: word & WINDOW != 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Event {
    PortRead { port: u16, width: Width },
    PortWrite { port: u16, width: Width, value: u32 },
    // The guest waits for an interrupt with interrupts enabled.
    Halted,
    Interruptible,
    Deadline,
    // The guest halted with interrupts disabled, triple faulted or left 64-bit mode.
    Shutdown,
    // An access to a guest physical page past the end of RAM.
    OutsideRam { page: u64 },
    // The world's arena has no frame for a page the guest touched; a later run retries.
    NoMemory,
    // An operation this machine does not carry, such as string port access.
    Unsupported { reason: u16 },
}

// What `GuestRun` answers when it is not a negative status.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Exit {
    pub event: Event,
    // The next run may carry an interrupt.
    pub interruptible: bool,
}

const KIND_MASK: u64 = 0xf;
const INTERRUPTIBLE: u64 = 1 << 4;
const WIDTH_SHIFT: u32 = 8;
const PAYLOAD_SHIFT: u32 = 16;
const STATUS_LIMIT: u64 = 4096;

const fn port_word(port: u16, width: Width) -> u64 {
    (width as u64) << WIDTH_SHIFT | (port as u64) << PAYLOAD_SHIFT
}

impl Exit {
    pub const fn encode(self) -> u64 {
        let body = match self.event {
            Event::PortRead { port, width } => 1 | port_word(port, width),
            Event::PortWrite { port, width, value } => {
                2 | port_word(port, width) | (value as u64) << VALUE_SHIFT
            }
            Event::Halted => 3,
            Event::Interruptible => 4,
            Event::Deadline => 5,
            Event::Shutdown => 6,
            Event::OutsideRam { page } => 7 | page << PAYLOAD_SHIFT,
            Event::NoMemory => 8,
            Event::Unsupported { reason } => 9 | (reason as u64) << PAYLOAD_SHIFT,
        };
        if self.interruptible {
            body | INTERRUPTIBLE
        } else {
            body
        }
    }

    // No exit has a width byte above four, so none reads as a small negative status.
    pub const fn decode(word: u64) -> Result<Self, u32> {
        let status = word.wrapping_neg();
        if status < STATUS_LIMIT && status != 0 {
            return Err(status as u32);
        }
        let port = (word >> PAYLOAD_SHIFT) as u16;
        let event = match (
            word & KIND_MASK,
            Width::from_bytes((word >> WIDTH_SHIFT) as u8),
        ) {
            (1, Some(width)) => Event::PortRead { port, width },
            (2, Some(width)) => Event::PortWrite {
                port,
                width,
                value: (word >> VALUE_SHIFT) as u32,
            },
            (3, _) => Event::Halted,
            (4, _) => Event::Interruptible,
            (5, _) => Event::Deadline,
            (6, _) => Event::Shutdown,
            (7, _) => Event::OutsideRam {
                page: word >> PAYLOAD_SHIFT,
            },
            (8, _) => Event::NoMemory,
            (9, _) => Event::Unsupported { reason: port },
            _ => return Err(crate::ring::status::UNAVAILABLE),
        };
        Ok(Self {
            event,
            interruptible: word & INTERRUPTIBLE != 0,
        })
    }
}
