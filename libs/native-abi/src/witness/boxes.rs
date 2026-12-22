pub const SECTOR_BYTES: usize = 512;
// The driver reads the media in batches of this many bytes, and every part of it starts on one.
pub const BATCH_BYTES: u64 = 16384;
// The media in the root of the boot volume, on a machine without a VirtIO block device.
pub const MEDIA_FILE: &str = "BOXES.IMG";
pub const KEY_BYTES: usize = 32;
pub const ORDER_BYTES: usize = 56;
pub const TEXT_BYTES: usize = SECTOR_BYTES - TEXT_AT;

const MAGIC: [u8; 8] = *b"BEDRKBOX";
const TEXT_LENGTH_AT: usize = ORDER_BYTES;
const TEXT_AT: usize = TEXT_LENGTH_AT + 8;

// Sector 0 of the media. One sector per step follows it, then the kernel, the initial file system
// and the root image, each from the next batch boundary.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    pub key: [u8; KEY_BYTES],
    pub wall_seconds: u64,
    pub steps: u32,
    pub kernel: u32,
    pub initramfs: u32,
    pub root: u32,
}

impl Header {
    pub fn encode(&self) -> [u8; SECTOR_BYTES] {
        let mut sector = [0; SECTOR_BYTES];
        sector[..8].copy_from_slice(&MAGIC);
        sector[8..40].copy_from_slice(&self.key);
        sector[40..48].copy_from_slice(&self.wall_seconds.to_le_bytes());
        let sizes = [self.steps, self.kernel, self.initramfs, self.root];
        for (field, size) in sector[48..64].chunks_exact_mut(4).zip(sizes) {
            field.copy_from_slice(&size.to_le_bytes());
        }
        sector
    }

    pub fn decode(sector: &[u8; SECTOR_BYTES]) -> Option<Self> {
        let size = |at: usize| {
            let size = u32::from_le_bytes(sector.get(at..at + 4)?.try_into().ok()?);
            (size != 0).then_some(size)
        };
        sector.starts_with(&MAGIC).then_some(())?;
        Some(Self {
            key: sector.get(8..40)?.try_into().ok()?,
            wall_seconds: u64::from_le_bytes(sector.get(40..48)?.try_into().ok()?),
            steps: size(48)?,
            kernel: size(52)?,
            initramfs: size(56)?,
            root: size(60)?,
        })
    }

    pub fn control_bytes(&self) -> u64 {
        (1 + u64::from(self.steps)) * SECTOR_BYTES as u64
    }

    // Where the kernel, the initial file system and the root image start, and where the media ends.
    pub fn bounds(&self) -> [u64; 4] {
        let after = |start: u64, bytes: u64| (start + bytes).next_multiple_of(BATCH_BYTES);
        let kernel = after(0, self.control_bytes());
        let initramfs = after(kernel, self.kernel.into());
        let root = after(initramfs, self.initramfs.into());
        [kernel, initramfs, root, after(root, self.root.into())]
    }
}

// A signed order and what to type into the box it starts. The text is input to a guest and
// carries no authority.
pub fn step(order: &[u8; ORDER_BYTES], text: &str) -> Option<[u8; SECTOR_BYTES]> {
    let mut sector = [0; SECTOR_BYTES];
    sector[..ORDER_BYTES].copy_from_slice(order);
    sector[TEXT_LENGTH_AT..TEXT_AT].copy_from_slice(&(text.len() as u64).to_le_bytes());
    sector
        .get_mut(TEXT_AT..TEXT_AT + text.len())?
        .copy_from_slice(text.as_bytes());
    Some(sector)
}

pub fn read_step(sector: &[u8; SECTOR_BYTES]) -> Option<(&[u8; ORDER_BYTES], &[u8])> {
    let (order, rest) = sector.split_first_chunk::<ORDER_BYTES>()?;
    let (length, text) = rest.split_first_chunk::<8>()?;
    let length = usize::try_from(u64::from_le_bytes(*length)).ok()?;
    Some((order, text.get(..length)?))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Reason {
    Unproven = 1,
    Malformed,
    Replayed,
    ForeignGroup,
    // The box is absent, already there or past what the table holds.
    Unfit,
}

// What the world manager saw, as the exit status of a program that does nothing else.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Report {
    Ready { subject: u16 },
    // The first image was taken after the box had answered this many `id`s.
    Frozen { identities: u32 },
    Identity { subject: u16, prefix: u32 },
    // One of the eight big-endian words of the digest the guest read off its disk.
    Disk { index: u16, word: u32 },
    Network { subject: u16 },
    Ran { subject: u16 },
    Reseeded { subject: u16 },
    // A command the guest answered with anything but success.
    Failed { subject: u16 },
    Refused { reason: Reason, step: u32 },
    // The guest powered itself off after it had announced itself this many times.
    Ended { subject: u16, boots: u32 },
    Killed { subject: u16 },
    // The monitor ended without the guest powering off.
    Crashed { subject: u16, detail: u32 },
    // What the guest read back from the device it owns, by the start of its digest.
    Drive { subject: u16, prefix: u32 },
}

const TAG: u64 = 0xb0;

impl Report {
    pub const fn encode(self) -> u64 {
        let (kind, subject, value) = match self {
            Self::Ready { subject } => (1, subject, 0),
            Self::Frozen { identities } => (2, 0, identities),
            Self::Identity { subject, prefix } => (3, subject, prefix),
            Self::Disk { index, word } => (4, index, word),
            Self::Network { subject } => (5, subject, 0),
            Self::Ran { subject } => (6, subject, 0),
            Self::Reseeded { subject } => (7, subject, 0),
            Self::Failed { subject } => (8, subject, 0),
            Self::Refused { reason, step } => (9, reason as u16, step),
            Self::Ended { subject, boots } => (10, subject, boots),
            Self::Killed { subject } => (11, subject, 0),
            Self::Crashed { subject, detail } => (12, subject, detail),
            Self::Drive { subject, prefix } => (13, subject, prefix),
        };
        TAG << 56 | kind << 48 | (subject as u64) << 32 | value as u64
    }

    pub const fn decode(status: u64) -> Option<Self> {
        if status >> 56 != TAG {
            return None;
        }
        let (subject, value) = ((status >> 32) as u16, status as u32);
        Some(match (status >> 48) as u8 {
            1 => Self::Ready { subject },
            2 => Self::Frozen { identities: value },
            3 => Self::Identity {
                subject,
                prefix: value,
            },
            4 => Self::Disk {
                index: subject,
                word: value,
            },
            5 => Self::Network { subject },
            6 => Self::Ran { subject },
            7 => Self::Reseeded { subject },
            8 => Self::Failed { subject },
            9 => Self::Refused {
                reason: match subject {
                    1 => Reason::Unproven,
                    2 => Reason::Malformed,
                    3 => Reason::Replayed,
                    4 => Reason::ForeignGroup,
                    5 => Reason::Unfit,
                    _ => return None,
                },
                step: value,
            },
            10 => Self::Ended {
                subject,
                boots: value,
            },
            11 => Self::Killed { subject },
            12 => Self::Crashed {
                subject,
                detail: value,
            },
            13 => Self::Drive {
                subject,
                prefix: value,
            },
            _ => return None,
        })
    }
}
