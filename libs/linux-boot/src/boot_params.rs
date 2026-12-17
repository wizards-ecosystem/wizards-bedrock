use core::fmt;
use core::ops::Range;

use super::{
    Entry64, IDENTITY_TABLE_PAGES, ImageError, KernelImage, LOADED_HIGH, LoadPlan, MIN_LOAD_ADDRESS,
    field,
};

pub const BOOT_PAGE_BYTES: usize = 4096;
pub const STAGING_PREFIX_BYTES: usize = 0x26c;

const SETUP_HEADER: usize = 0x1f1;
const PROTOCOL_2_15: u16 = 0x020f;
const COMMAND_LINE_LIMIT: usize = 2047;
const PARAMS_ADDRESS: u32 = 0x1000;
const CMDLINE_ADDRESS: u32 = 0x2000;
pub(super) const GDT_ADDRESS: u32 = CMDLINE_ADDRESS + BOOT_PAGE_BYTES as u32;
const LEGACY_HOLE: u64 = 0xa0000;
pub(super) const MAX_RAM: u64 = 3 << 30;

const E820_COUNT: usize = 0x1e8;
const E820_TABLE: usize = 0x2d0;
const E820_BYTES: usize = 20;
const E820_RAM: u32 = 1;
const E820_RESERVED: u32 = 2;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootError {
    Image(ImageError),
    UnsupportedHeader,
    TruncatedSetupHeader,
    NotPc,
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
            Self::NotPc => "this profile only stages the standard PC boot protocol",
            Self::InvalidRam => "guest RAM must be page-aligned, above 1 MiB and at most 3 GiB",
            Self::InvalidCommandLine => {
                "the command line does not fit the guest command page or contains a NUL"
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
    pub(super) protocol: u16,
    pub(super) kernel: LoadPlan,
    pub(super) parameters: Range<u64>,
    pub(super) command_line: Range<u64>,
}

impl StagedBoot {
    pub fn protocol(&self) -> u16 {
        self.protocol
    }

    pub fn kernel(&self) -> &LoadPlan {
        &self.kernel
    }

    pub fn parameters(&self) -> Range<u64> {
        self.parameters.clone()
    }

    pub fn command_line(&self) -> Range<u64> {
        self.command_line.clone()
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
        STAGING_PREFIX_BYTES
    } else {
        0x268
    };
    if image.protocol > PROTOCOL_2_15 || image.header_end != expected_end {
        return Err(BootError::UnsupportedHeader);
    }
    let header = prefix
        .get(..image.header_end)
        .ok_or(BootError::TruncatedSetupHeader)?;
    if u32::from_le_bytes(field(header, 0x23c)) != 0 {
        return Err(BootError::NotPc);
    }
    if !(MIN_LOAD_ADDRESS + 1..=MAX_RAM).contains(&ram_bytes)
        || !ram_bytes.is_multiple_of(BOOT_PAGE_BYTES as u64)
    {
        return Err(BootError::InvalidRam);
    }
    let declared_command_limit = u32::from_le_bytes(field(header, 0x238));
    if u64::from(declared_command_limit) >= BOOT_PAGE_BYTES as u64
        || command_line.len() > COMMAND_LINE_LIMIT.min(declared_command_limit as usize)
        || command_line.contains(&0)
    {
        return Err(BootError::InvalidCommandLine);
    }

    let kernel = image.place(MIN_LOAD_ADDRESS..ram_bytes)?;
    let kernel_base =
        u32::try_from(kernel.destination.start).map_err(|_| ImageError::NoPlacement)?;
    let parameters = u64::from(PARAMS_ADDRESS)..u64::from(CMDLINE_ADDRESS);
    let command_range = u64::from(CMDLINE_ADDRESS)..u64::from(GDT_ADDRESS);

    zero_page.fill(0);
    command_page.fill(0);
    command_page[..command_line.len()].copy_from_slice(command_line);
    zero_page[SETUP_HEADER..header.len()].copy_from_slice(&header[SETUP_HEADER..]);
    zero_page[0x208..0x20c].fill(0);
    zero_page[0x210] = 0xff;
    zero_page[0x211] = LOADED_HIGH;
    zero_page[0x214..0x218].copy_from_slice(&kernel_base.to_le_bytes());
    zero_page[0x218..0x228].fill(0);
    zero_page[0x228..0x22c].copy_from_slice(&CMDLINE_ADDRESS.to_le_bytes());
    zero_page[0x240..0x248].fill(0);
    zero_page[0x250..0x258].fill(0);
    write_e820(zero_page, ram_bytes);

    Ok(StagedBoot {
        protocol: image.protocol,
        kernel,
        parameters,
        command_line: command_range,
    })
}

pub fn load_guest(
    image: &[u8],
    command_line: &[u8],
    guest: &mut [u8],
) -> Result<StagedBoot, BootError> {
    let ram_bytes = guest.len() as u64;
    let low = guest
        .get_mut(PARAMS_ADDRESS as usize..super::paging::TABLES_END as usize)
        .ok_or(BootError::InvalidRam)?;
    let (pages, _) = low.as_chunks_mut::<BOOT_PAGE_BYTES>();
    let [params, command, gdt, tables @ ..] = pages else {
        return Err(BootError::InvalidRam);
    };
    let tables: &mut [[u8; BOOT_PAGE_BYTES]; IDENTITY_TABLE_PAGES] =
        tables.try_into().map_err(|_| BootError::InvalidRam)?;
    let staged = stage_boot(
        image,
        image.len() as u64,
        ram_bytes,
        command_line,
        params,
        command,
    )?;
    let descriptors = Entry64::gdt_bytes();
    gdt.fill(0);
    gdt[..descriptors.len()].copy_from_slice(descriptors);
    staged.write_identity_tables(tables);

    let kernel = staged.kernel();
    let body = &image[kernel.file.start as usize..kernel.file.end as usize];
    let window = &mut guest[kernel.reserved.start as usize..kernel.reserved.end as usize];
    let (destination, tail) = window.split_at_mut(body.len());
    destination.copy_from_slice(body);
    tail.fill(0);
    Ok(staged)
}

fn write_e820(zero_page: &mut [u8; BOOT_PAGE_BYTES], ram_bytes: u64) {
    let low_ram = super::paging::TABLES_END;
    let entries = [
        (0, low_ram, E820_RESERVED),
        (low_ram, LEGACY_HOLE, E820_RAM),
        (LEGACY_HOLE, MIN_LOAD_ADDRESS, E820_RESERVED),
        (MIN_LOAD_ADDRESS, ram_bytes, E820_RAM),
    ];
    zero_page[E820_COUNT] = entries.len() as u8;
    for ((start, end, kind), entry) in entries
        .into_iter()
        .zip(zero_page[E820_TABLE..].chunks_exact_mut(E820_BYTES))
    {
        entry[..8].copy_from_slice(&start.to_le_bytes());
        entry[8..16].copy_from_slice(&(end - start).to_le_bytes());
        entry[16..20].copy_from_slice(&kind.to_le_bytes());
    }
}
