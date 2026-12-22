use core::fmt;

use crate::{BARS, Bar, HEADER_BYTES, HeaderType, Window, header};

const HAS_CAPABILITIES: u32 = 1 << 20;
const CAPABILITY_POINTER: u16 = 0x34;
const CARDBUS_CAPABILITY_POINTER: u16 = 0x14;
const CONFIG_WORD: u16 = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CapabilityError {
    Unavailable(u16),
    UnsupportedHeader(u8),
    InvalidPointer(u16),
    Cycle(u16),
}

impl fmt::Display for CapabilityError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unavailable(offset) => {
                write!(formatter, "pci configuration is unavailable at {offset:#x}")
            }
            Self::UnsupportedHeader(layout) => {
                write!(
                    formatter,
                    "pci header layout {layout} has no known capability pointer"
                )
            }
            Self::InvalidPointer(offset) => {
                write!(formatter, "invalid pci capability pointer {offset:#x}")
            }
            Self::Cycle(offset) => write!(formatter, "pci capability list repeats {offset:#x}"),
        }
    }
}

impl core::error::Error for CapabilityError {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Capability {
    offset: u16,
    word: u32,
}

impl Capability {
    pub const fn id(self) -> u8 {
        self.word as u8
    }

    pub const fn header(self) -> u32 {
        self.word
    }

    pub(crate) const fn offset(self) -> u16 {
        self.offset
    }

    pub const fn fits(self, bytes: u16) -> bool {
        bytes <= HEADER_BYTES - self.offset
    }

    pub fn read_word(
        self,
        relative: u16,
        read: impl FnOnce(u16) -> Option<u32>,
    ) -> Result<u32, CapabilityError> {
        if !relative.is_multiple_of(CONFIG_WORD)
            || !relative
                .checked_add(CONFIG_WORD)
                .is_some_and(|end| self.fits(end))
        {
            return Err(CapabilityError::InvalidPointer(self.offset));
        }
        let offset = self.offset + relative;
        read(offset).ok_or(CapabilityError::Unavailable(offset))
    }
}

#[derive(Debug)]
pub struct Capabilities {
    first_legal: u16,
    next: u16,
    visited: u64,
}

impl Capabilities {
    pub fn open(
        layout: HeaderType,
        mut read: impl FnMut(u16) -> Option<u32>,
    ) -> Result<Self, CapabilityError> {
        if read_at(header::COMMAND, &mut read)? & HAS_CAPABILITIES == 0 {
            return Ok(Self {
                first_legal: HEADER_BYTES,
                next: 0,
                visited: 0,
            });
        }
        let (pointer, first_legal) = match layout.layout() {
            0 | 1 => (CAPABILITY_POINTER, 0x40),
            2 => (CARDBUS_CAPABILITY_POINTER, 0x48),
            other => return Err(CapabilityError::UnsupportedHeader(other)),
        };
        let next = u16::from(read_at(pointer, read)? as u8);
        Ok(Self {
            first_legal,
            next,
            visited: 0,
        })
    }

    pub fn next(
        &mut self,
        read: impl FnOnce(u16) -> Option<u32>,
    ) -> Result<Option<Capability>, CapabilityError> {
        let offset = core::mem::take(&mut self.next);
        if offset == 0 {
            return Ok(None);
        }
        if offset < self.first_legal
            || offset >= HEADER_BYTES
            || !offset.is_multiple_of(CONFIG_WORD)
        {
            return Err(CapabilityError::InvalidPointer(offset));
        }
        let visited = 1u64 << (offset / CONFIG_WORD);
        if self.visited & visited != 0 {
            return Err(CapabilityError::Cycle(offset));
        }
        let word = read_at(offset, read)?;
        self.visited |= visited;
        self.next = u16::from((word >> 8) as u8);
        Ok(Some(Capability { offset, word }))
    }
}

fn read_at(offset: u16, read: impl FnOnce(u16) -> Option<u32>) -> Result<u32, CapabilityError> {
    read(offset)
        .filter(|value| *value != u32::MAX)
        .ok_or(CapabilityError::Unavailable(offset))
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MemoryBarRange {
    bar: u8,
    offset: u32,
    bytes: u32,
}

impl MemoryBarRange {
    pub const fn bar(self) -> u8 {
        self.bar
    }

    pub fn offset_for(self, relative: u32, bytes: u32) -> Option<usize> {
        if relative.checked_add(bytes)? > self.bytes {
            return None;
        }
        usize::try_from(u64::from(self.offset) + u64::from(relative)).ok()
    }

    pub fn checked(bar: u8, offset: u32, bytes: u32, window: Window) -> Option<Self> {
        let Bar::Memory { address, .. } = window.bar else {
            return None;
        };
        let end = u64::from(offset) + u64::from(bytes);
        (usize::from(bar) < BARS
            && address != 0
            && bytes != 0
            && end <= window.size
            && address.checked_add(end).is_some())
        .then_some(Self { bar, offset, bytes })
    }

    pub const fn overlaps(self, other: Self) -> bool {
        self.bar == other.bar
            && (self.offset as u64) < other.offset as u64 + other.bytes as u64
            && (other.offset as u64) < self.offset as u64 + self.bytes as u64
    }
}

impl fmt::Display for MemoryBarRange {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "BAR{}+{:#x}/{}B",
            self.bar, self.offset, self.bytes
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MsixError {
    Configuration(CapabilityError),
    Table,
    Pending,
    Overlap,
}

impl fmt::Display for MsixError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(error) => write!(formatter, "{error}"),
            Self::Table => formatter.write_str("invalid MSI-X table range"),
            Self::Pending => formatter.write_str("invalid MSI-X pending array range"),
            Self::Overlap => formatter.write_str("the MSI-X table overlaps its pending array"),
        }
    }
}

impl core::error::Error for MsixError {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Msix {
    capability: Capability,
    table: MemoryBarRange,
    pending: MemoryBarRange,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MsixControl {
    Disabled,
    Masked,
    Enabled,
}

impl Msix {
    pub const ID: u8 = 0x11;
    pub const ENTRY_BYTES: u32 = 16;

    pub fn read(
        capability: Capability,
        mut configuration: impl FnMut(u16) -> Option<u32>,
        mut window: impl FnMut(u8) -> Option<Window>,
    ) -> Result<Self, MsixError> {
        if capability.id() != Self::ID {
            return Err(MsixError::Table);
        }
        let vectors = ((capability.header() >> 16) as u16 & 0x07ff) + 1;
        let table = capability
            .read_word(4, &mut configuration)
            .map_err(MsixError::Configuration)?;
        let pending = capability
            .read_word(8, configuration)
            .map_err(MsixError::Configuration)?;
        let table = msix_range(table, u32::from(vectors) * Self::ENTRY_BYTES, &mut window)
            .ok_or(MsixError::Table)?;
        let pending = msix_range(pending, u32::from(vectors).div_ceil(64) * 8, window)
            .ok_or(MsixError::Pending)?;
        if table.overlaps(pending) {
            return Err(MsixError::Overlap);
        }
        Ok(Self {
            capability,
            table,
            pending,
        })
    }

    pub const fn overlaps(self, region: MemoryBarRange) -> bool {
        self.table.overlaps(region) || self.pending.overlaps(region)
    }

    pub const fn vectors(self) -> u16 {
        ((self.capability.header() >> 16) as u16 & 0x07ff) + 1
    }

    pub const fn table(self) -> MemoryBarRange {
        self.table
    }

    pub const fn capability_offset(self) -> u16 {
        self.capability.offset
    }

    pub const fn control_word(self, current: u32, control: MsixControl) -> Option<u32> {
        const ENABLE: u32 = 1 << 31;
        const MASK_ALL: u32 = 1 << 30;
        let stable = current & !(ENABLE | MASK_ALL);
        if stable != self.capability.header() & !(ENABLE | MASK_ALL) {
            return None;
        }
        Some(
            stable
                | match control {
                    MsixControl::Disabled => MASK_ALL,
                    MsixControl::Masked => ENABLE | MASK_ALL,
                    MsixControl::Enabled => ENABLE,
                },
        )
    }
}

fn msix_range(
    word: u32,
    bytes: u32,
    window: impl FnOnce(u8) -> Option<Window>,
) -> Option<MemoryBarRange> {
    let bar = (word & 7) as u8;
    MemoryBarRange::checked(bar, word & !7, bytes, window(bar)?)
}
