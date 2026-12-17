#![no_std]
#![forbid(unsafe_code)]

use core::fmt;
use core::ops::Range;

mod boot_params;
mod entry64;
mod paging;

pub use boot_params::{
    BOOT_PAGE_BYTES, BOOTSTRAP_PAGES, BootError, GuestImagePages, STAGING_PREFIX_BYTES, StagedBoot,
    load_guest, stage_boot,
};

pub use entry64::{Entry64, IdentityRun};
pub use paging::IDENTITY_TABLE_PAGES;

pub const HEADER_BYTES: usize = 0x264;
const HEADER_JUMP_BASE: u16 = 0x202;
const ENTRY64: u64 = 0x200;
const LOADED_HIGH: u8 = 1;
const MIN_LOAD_ADDRESS: u64 = 1 << 20;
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
pub struct KernelImage {
    protocol: u16,
    header_end: usize,
    protected_file: Range<u64>,
    preferred: u64,
    alignment: u64,
    init_size: u64,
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
    pub fn parse(prefix: &[u8], file_bytes: u64) -> Result<Self, ImageError> {
        let h = prefix
            .first_chunk::<HEADER_BYTES>()
            .ok_or(ImageError::ShortHeader)?;
        if h[0x1fe..0x200] != [0x55, 0xaa] || &h[0x202..0x206] != b"HdrS" {
            return Err(ImageError::BadSignature);
        }
        let jump = h[0x201];
        let header_end = usize::from(HEADER_JUMP_BASE + u16::from(jump));
        if h[0x200] != 0xeb || jump > 0x7f || header_end < HEADER_BYTES {
            return Err(ImageError::ShortDeclaredHeader);
        }
        let protocol = u16::from_le_bytes(field(h, 0x206));
        if protocol < 0x020c {
            return Err(ImageError::UnsupportedProtocol);
        }
        if h[0x211] & LOADED_HIGH == 0 || u16::from_le_bytes(field(h, 0x236)) & 1 == 0 {
            return Err(ImageError::NotHighLoaded64Bit);
        }
        if h[0x234] == 0 {
            return Err(ImageError::NotRelocatable);
        }
        let alignment = u32::from_le_bytes(field(h, 0x230));
        if !alignment.is_power_of_two() {
            return Err(ImageError::InvalidAlignment);
        }
        let setup_sects = match h[0x1f1] {
            0 => 4,
            sectors => sectors,
        };
        let start = (u64::from(setup_sects) + 1) * 512;
        let bytes = u64::from(u32::from_le_bytes(field(h, 0x1f4))) * 16;
        let end = start + bytes;
        if bytes <= ENTRY64 || end > file_bytes {
            return Err(ImageError::InvalidProtectedImage);
        }
        let init_size = u64::from(u32::from_le_bytes(field(h, 0x260)));
        if init_size < bytes {
            return Err(ImageError::InvalidInitWindow);
        }
        Ok(Self {
            protocol,
            header_end,
            protected_file: start..end,
            preferred: u64::from_le_bytes(field(h, 0x258)),
            alignment: u64::from(alignment),
            init_size,
        })
    }

    pub fn protocol(&self) -> u16 {
        self.protocol
    }

    pub fn place(&self, available: Range<u64>) -> Result<LoadPlan, ImageError> {
        let lowest = available.start.max(MIN_LOAD_ADDRESS).max(self.preferred);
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
