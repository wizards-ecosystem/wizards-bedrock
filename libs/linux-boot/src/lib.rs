#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

use core::fmt;
use core::ops::Range;

mod boot_params;
mod entry64;
mod layout;
mod offset;
mod paging;

pub use boot_params::{
    AcpiTables, BootError, BootPages, BootRequest, RNG_SEED_BYTES, STAGING_PREFIX_BYTES,
    StagedBoot, stage_boot,
};
pub use entry64::Entry64;
pub use layout::{BOOT_PAGE_BYTES, IDENTITY_TABLE_PAGES};

use crate::layout::HIGH_MEMORY;

const HEADER_BYTES: usize = offset::HANDOVER_OFFSET;
const BOOT_SIGNATURE: u16 = 0xaa55;
const HEADER_MAGIC: u32 = u32::from_le_bytes(*b"HdrS");
const SHORT_JUMP: u8 = 0xeb;
const MIN_PROTOCOL: u16 = 0x020c;
const LOADED_HIGH: u8 = 1;
const KERNEL_64: u16 = 1;
const DEFAULT_SETUP_SECTS: u8 = 4;
const SECTOR_BYTES: u64 = 512;
const PARAGRAPH_BYTES: u64 = 16;
const ENTRY64: u64 = 0x200;
const LOW_MEMORY_END: u64 = 1 << 32;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ImageError {
    ShortHeader,
    BadSignature,
    ShortDeclaredHeader,
    UnsupportedProtocol,
    NotHighLoaded64Bit,
    NotRelocatable,
    InvalidAlignment,
    InvalidInitWindow,
    InvalidProtectedImage,
    NoPlacement,
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::ShortHeader => "truncated Linux setup header",
            Self::BadSignature => "not an x86 Linux boot image",
            Self::ShortDeclaredHeader => "setup header does not declare the required fields",
            Self::UnsupportedProtocol => "Linux boot protocol 2.12 or newer is required",
            Self::NotHighLoaded64Bit => "the image has no high-loaded 64-bit kernel entry",
            Self::NotRelocatable => "this direct-load profile requires a relocatable kernel",
            Self::InvalidAlignment => "kernel alignment is not a nonzero power of two",
            Self::InvalidInitWindow => {
                "the declared initialization window cannot hold the protected image"
            }
            Self::InvalidProtectedImage => {
                "the protected kernel or its entry falls outside the image"
            }
            Self::NoPlacement => {
                "the kernel will not fit in the supplied guest RAM window below 4 GiB"
            }
        })
    }
}

impl core::error::Error for ImageError {}

#[derive(Clone, Debug, Eq, PartialEq)]
struct KernelImage {
    protocol: u16,
    header_end: usize,
    protected_file: Range<u64>,
    preferred: u64,
    alignment: u64,
    init_size: u64,
    initrd_limit: u64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LoadPlan {
    pub file: Range<u64>,
    pub destination: Range<u64>,
    pub reserved: Range<u64>,
    pub entry: u64,
}

fn field<const N: usize>(header: &[u8], at: usize) -> [u8; N] {
    let mut value = [0; N];
    value.copy_from_slice(&header[at..at + N]);
    value
}

impl KernelImage {
    fn parse(prefix: &[u8], file_bytes: u64) -> Result<Self, ImageError> {
        let h = prefix
            .first_chunk::<HEADER_BYTES>()
            .ok_or(ImageError::ShortHeader)?;
        if u16::from_le_bytes(field(h, offset::BOOT_FLAG)) != BOOT_SIGNATURE
            || u32::from_le_bytes(field(h, offset::HEADER)) != HEADER_MAGIC
        {
            return Err(ImageError::BadSignature);
        }
        let [opcode, displacement]: [u8; 2] = field(h, offset::JUMP);
        let header_end = offset::HEADER + usize::from(displacement);
        if opcode != SHORT_JUMP || i8::try_from(displacement).is_err() || header_end < HEADER_BYTES
        {
            return Err(ImageError::ShortDeclaredHeader);
        }
        let protocol = u16::from_le_bytes(field(h, offset::VERSION));
        if protocol < MIN_PROTOCOL {
            return Err(ImageError::UnsupportedProtocol);
        }
        if h[offset::LOADFLAGS] & LOADED_HIGH == 0
            || u16::from_le_bytes(field(h, offset::XLOADFLAGS)) & KERNEL_64 == 0
        {
            return Err(ImageError::NotHighLoaded64Bit);
        }
        if h[offset::RELOCATABLE_KERNEL] == 0 {
            return Err(ImageError::NotRelocatable);
        }
        let alignment = u32::from_le_bytes(field(h, offset::KERNEL_ALIGNMENT));
        if !alignment.is_power_of_two() {
            return Err(ImageError::InvalidAlignment);
        }
        let setup_sects = match h[offset::SETUP_SECTS] {
            0 => DEFAULT_SETUP_SECTS,
            sectors => sectors,
        };
        let start = (u64::from(setup_sects) + 1) * SECTOR_BYTES;
        let bytes = u64::from(u32::from_le_bytes(field(h, offset::SYSSIZE))) * PARAGRAPH_BYTES;
        let end = start + bytes;
        if bytes <= ENTRY64 || end > file_bytes {
            return Err(ImageError::InvalidProtectedImage);
        }
        let init_size = u64::from(u32::from_le_bytes(field(h, offset::INIT_SIZE)));
        if init_size < bytes {
            return Err(ImageError::InvalidInitWindow);
        }
        Ok(Self {
            protocol,
            header_end,
            protected_file: start..end,
            preferred: u64::from_le_bytes(field(h, offset::PREF_ADDRESS)),
            alignment: u64::from(alignment),
            init_size,
            initrd_limit: u64::from(u32::from_le_bytes(field(h, offset::INITRD_ADDR_MAX))) + 1,
        })
    }

    fn place(&self, available: Range<u64>) -> Result<LoadPlan, ImageError> {
        let lowest = available.start.max(HIGH_MEMORY).max(self.preferred);
        let base = lowest
            .checked_next_multiple_of(self.alignment)
            .ok_or(ImageError::NoPlacement)?;
        let bytes = self.protected_file.end - self.protected_file.start;
        let end = base
            .checked_add(self.init_size)
            .filter(|&end| end <= available.end.min(LOW_MEMORY_END))
            .ok_or(ImageError::NoPlacement)?;
        Ok(LoadPlan {
            file: self.protected_file.clone(),
            destination: base..base + bytes,
            reserved: base..end,
            entry: base + ENTRY64,
        })
    }
}

#[cfg(test)]
mod tests;
