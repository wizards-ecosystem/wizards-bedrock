use core::fmt;
use core::ops::Range;

use crate::layout::{
    self, BOOT_PAGE_BYTES, COMMAND_PAGE, GDT_PAGE, HIGH_MEMORY, IDENTITY_TABLE_PAGES, LARGE_PAGE,
    LEGACY_HOLE, MAX_RAM, PAGE, ZERO_PAGE,
};
use crate::{Entry64, ImageError, KernelImage, LOADED_HIGH, LoadPlan, field, offset, paging};

pub const STAGING_PREFIX_BYTES: usize = offset::HEADER_END;

const PROTOCOL_2_15: u16 = 0x020f;
const UNDEFINED_LOADER: u8 = 0xff;
const COMMAND_POINTER: u32 = COMMAND_PAGE as u32;

mod e820 {
    pub(super) const ADDRESS: usize = 0;
    pub(super) const SIZE: usize = 8;
    pub(super) const KIND: usize = 16;
    pub(super) const BYTES: usize = 20;
    pub(super) const RAM: u32 = 1;
    pub(super) const RESERVED: u32 = 2;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootError {
    Image(ImageError),
    UnsupportedHeader,
    TruncatedSetupHeader,
    InvalidRam,
    InvalidCommandLine,
}

impl fmt::Display for BootError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Image(error) => return fmt::Display::fmt(error, f),
            Self::UnsupportedHeader => {
                "the setup header is outside the supported Linux boot protocol layout"
            }
            Self::TruncatedSetupHeader => "the declared Linux setup header is truncated",
            Self::InvalidRam => "guest RAM must be page-aligned, above 1 MiB and at most 3 GiB",
            Self::InvalidCommandLine => {
                "the command line is too long for the image or the command page, or contains a NUL"
            }
        };
        f.write_str(message)
    }
}

impl core::error::Error for BootError {}

impl From<ImageError> for BootError {
    fn from(error: ImageError) -> Self {
        Self::Image(error)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StagedBoot {
    protocol: u16,
    kernel: LoadPlan,
    ram_bytes: u64,
}

impl StagedBoot {
    pub const PARAMETERS: Range<u64> = ZERO_PAGE..COMMAND_PAGE;
    pub const COMMAND_LINE: Range<u64> = COMMAND_PAGE..GDT_PAGE;

    pub fn protocol(&self) -> u16 {
        self.protocol
    }

    pub fn kernel(&self) -> &LoadPlan {
        &self.kernel
    }

    pub fn entry64(&self) -> Entry64 {
        Entry64 {
            rip: self.kernel.entry,
            rsi: ZERO_PAGE,
        }
    }

    pub fn identity_map(&self) -> Range<u64> {
        0..self.ram_bytes.next_multiple_of(LARGE_PAGE)
    }

    pub fn write_identity_tables(
        &self,
        tables: &mut [[u8; BOOT_PAGE_BYTES]; IDENTITY_TABLE_PAGES],
    ) {
        paging::write_identity_tables(tables, self.identity_map().end);
    }
}

pub fn stage_boot(
    prefix: &[u8],
    file_bytes: u64,
    ram_bytes: u64,
    command_line: &[u8],
    zero_page: &mut [u8; BOOT_PAGE_BYTES],
    command_page: &mut [u8; BOOT_PAGE_BYTES],
) -> Result<StagedBoot, BootError> {
    let image = KernelImage::parse(prefix, file_bytes)?;
    let expected_end = if image.protocol == PROTOCOL_2_15 {
        offset::HEADER_END
    } else {
        offset::KERNEL_INFO_OFFSET
    };
    if image.protocol > PROTOCOL_2_15 || image.header_end != expected_end {
        return Err(BootError::UnsupportedHeader);
    }
    let header = prefix
        .get(..image.header_end)
        .ok_or(BootError::TruncatedSetupHeader)?;
    if !(HIGH_MEMORY + 1..=MAX_RAM).contains(&ram_bytes) || !ram_bytes.is_multiple_of(PAGE) {
        return Err(BootError::InvalidRam);
    }
    let declared = u32::from_le_bytes(field(header, offset::CMDLINE_SIZE));
    let command_limit = usize::try_from(declared)
        .unwrap_or(usize::MAX)
        .min(BOOT_PAGE_BYTES - 1);
    if command_line.len() > command_limit || command_line.contains(&0) {
        return Err(BootError::InvalidCommandLine);
    }

    let kernel = image.place(HIGH_MEMORY..ram_bytes)?;
    let kernel_base =
        u32::try_from(kernel.destination.start).map_err(|_| ImageError::NoPlacement)?;

    zero_page.fill(0);
    command_page.fill(0);
    command_page[..command_line.len()].copy_from_slice(command_line);
    zero_page[offset::SETUP_SECTS..header.len()].copy_from_slice(&header[offset::SETUP_SECTS..]);
    zero_page[offset::REALMODE_SWTCH..offset::START_SYS_SEG].fill(0);
    zero_page[offset::TYPE_OF_LOADER] = UNDEFINED_LOADER;
    zero_page[offset::LOADFLAGS] = LOADED_HIGH;
    zero_page[offset::CODE32_START..offset::RAMDISK_IMAGE]
        .copy_from_slice(&kernel_base.to_le_bytes());
    zero_page[offset::RAMDISK_IMAGE..offset::CMD_LINE_PTR].fill(0);
    zero_page[offset::CMD_LINE_PTR..offset::INITRD_ADDR_MAX]
        .copy_from_slice(&COMMAND_POINTER.to_le_bytes());
    zero_page[offset::HARDWARE_SUBARCH..offset::PAYLOAD_OFFSET].fill(0);
    zero_page[offset::SETUP_DATA..offset::PREF_ADDRESS].fill(0);
    write_e820(zero_page, ram_bytes);

    Ok(StagedBoot {
        protocol: image.protocol,
        kernel,
        ram_bytes,
    })
}

fn write_e820(zero_page: &mut [u8; BOOT_PAGE_BYTES], ram_bytes: u64) {
    let entries = [
        (0, layout::END, e820::RESERVED),
        (layout::END, LEGACY_HOLE, e820::RAM),
        (LEGACY_HOLE, HIGH_MEMORY, e820::RESERVED),
        (HIGH_MEMORY, ram_bytes, e820::RAM),
    ];
    zero_page[offset::E820_ENTRIES] = entries.len() as u8;
    for ((start, end, kind), entry) in entries
        .into_iter()
        .zip(zero_page[offset::E820_TABLE..].chunks_exact_mut(e820::BYTES))
    {
        entry[e820::ADDRESS..e820::SIZE].copy_from_slice(&start.to_le_bytes());
        entry[e820::SIZE..e820::KIND].copy_from_slice(&(end - start).to_le_bytes());
        entry[e820::KIND..].copy_from_slice(&kind.to_le_bytes());
    }
}
