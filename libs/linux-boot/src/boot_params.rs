use core::fmt;
use core::ops::Range;

use crate::layout::{
    self, BOOT_PAGE_BYTES, COMMAND_PAGE, GDT_PAGE, HIGH_MEMORY, IDENTITY_TABLE_PAGES, LARGE_PAGE,
    LEGACY_HOLE, MAX_RAM, PAGE, SETUP_DATA_PAGE, ZERO_PAGE,
};
use crate::{Entry64, ImageError, KernelImage, LOADED_HIGH, LoadPlan, field, offset, paging};

pub const STAGING_PREFIX_BYTES: usize = offset::HEADER_END;

const PROTOCOL_2_15: u16 = 0x020f;
const UNDEFINED_LOADER: u8 = 0xff;
pub const RNG_SEED_BYTES: usize = 32;

const RSDP_BYTES: u64 = 36;
const COMMAND_POINTER: u32 = COMMAND_PAGE as u32;

mod e820 {
    pub(super) const ADDRESS: usize = 0;
    pub(super) const SIZE: usize = 8;
    pub(super) const KIND: usize = 16;
    pub(super) const BYTES: usize = 20;
    pub(super) const RAM: u32 = 1;
    pub(super) const RESERVED: u32 = 2;
}

mod setup_data {
    pub(super) const KIND: usize = 8;
    pub(super) const LENGTH: usize = 12;
    pub(super) const PAYLOAD: usize = 16;
    pub(super) const RNG_SEED: u32 = 9;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BootError {
    Image(ImageError),
    UnsupportedHeader,
    TruncatedSetupHeader,
    InvalidRam,
    InvalidCommandLine,
    InvalidAcpiTables,
    NoInitrdPlacement,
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
            Self::InvalidAcpiTables => {
                "the ACPI tables must hold the root pointer in whole pages of guest memory that nothing else uses"
            }
            Self::NoInitrdPlacement => {
                "the initrd will not fit in guest RAM above the kernel and below the image's limit"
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
pub struct AcpiTables {
    pub reserved: Range<u64>,
    pub root_pointer: u64,
}

impl AcpiTables {
    fn fits(&self, ram_bytes: u64, kernel: &Range<u64>) -> bool {
        let Range { start, end } = self.reserved;
        let in_one_region = [
            layout::END..LEGACY_HOLE,
            LEGACY_HOLE..HIGH_MEMORY,
            HIGH_MEMORY..ram_bytes,
        ]
        .iter()
        .any(|region| region.start <= start && end <= region.end);
        start < end
            && start.is_multiple_of(PAGE)
            && end.is_multiple_of(PAGE)
            && in_one_region
            && !overlap(&self.reserved, kernel)
            && self.root_pointer >= start
            && self
                .root_pointer
                .checked_add(RSDP_BYTES)
                .is_some_and(|root_end| root_end <= end)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct BootRequest<'a> {
    pub prefix: &'a [u8],
    pub file_bytes: u64,
    pub ram_bytes: u64,
    pub command_line: &'a [u8],
    pub initrd_bytes: u64,
    pub acpi: Option<&'a AcpiTables>,
    pub rng_seed: &'a [u8; RNG_SEED_BYTES],
}

#[derive(Debug)]
pub struct BootPages<'a> {
    pub parameters: &'a mut [u8; BOOT_PAGE_BYTES],
    pub command_line: &'a mut [u8; BOOT_PAGE_BYTES],
    pub setup_data: &'a mut [u8; BOOT_PAGE_BYTES],
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StagedBoot {
    protocol: u16,
    kernel: LoadPlan,
    initrd: Range<u64>,
    ram_bytes: u64,
}

impl StagedBoot {
    pub const PARAMETERS: Range<u64> = ZERO_PAGE..COMMAND_PAGE;
    pub const COMMAND_LINE: Range<u64> = COMMAND_PAGE..GDT_PAGE;
    pub const SETUP_DATA: Range<u64> = SETUP_DATA_PAGE..layout::END;

    pub fn protocol(&self) -> u16 {
        self.protocol
    }

    pub fn kernel(&self) -> &LoadPlan {
        &self.kernel
    }

    pub fn initrd(&self) -> &Range<u64> {
        &self.initrd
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

fn overlap(a: &Range<u64>, b: &Range<u64>) -> bool {
    a.start < b.end && b.start < a.end
}

fn place_initrd(
    bytes: u64,
    ceiling: u64,
    kernel: &Range<u64>,
    acpi: Option<&AcpiTables>,
) -> Option<Range<u64>> {
    if bytes == 0 {
        return Some(0..0);
    }
    let below = |ceiling: u64| {
        let start = ceiling.checked_sub(bytes)? / PAGE * PAGE;
        Some(start..start + bytes)
    };
    let mut initrd = below(ceiling)?;
    if let Some(tables) = acpi
        && overlap(&initrd, &tables.reserved)
    {
        initrd = below(tables.reserved.start)?;
    }
    (initrd.start >= kernel.end).then_some(initrd)
}

pub fn stage_boot(
    request: &BootRequest<'_>,
    pages: BootPages<'_>,
) -> Result<StagedBoot, BootError> {
    let &BootRequest {
        prefix,
        file_bytes,
        ram_bytes,
        command_line,
        initrd_bytes,
        acpi,
        rng_seed,
    } = request;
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
    if acpi.is_some_and(|tables| !tables.fits(ram_bytes, &kernel.reserved)) {
        return Err(BootError::InvalidAcpiTables);
    }
    let initrd = place_initrd(
        initrd_bytes,
        ram_bytes.min(image.initrd_limit),
        &kernel.reserved,
        acpi,
    )
    .ok_or(BootError::NoInitrdPlacement)?;
    let [initrd_start, initrd_size] = [initrd.start, initrd_bytes].map(u32::try_from);
    let (Ok(initrd_start), Ok(initrd_size)) = (initrd_start, initrd_size) else {
        return Err(BootError::NoInitrdPlacement);
    };

    let BootPages {
        parameters: zero_page,
        command_line: command_page,
        setup_data: setup_page,
    } = pages;

    zero_page.fill(0);
    command_page.fill(0);
    command_page[..command_line.len()].copy_from_slice(command_line);
    zero_page[offset::SETUP_SECTS..header.len()].copy_from_slice(&header[offset::SETUP_SECTS..]);
    zero_page[offset::REALMODE_SWTCH..offset::START_SYS_SEG].fill(0);
    zero_page[offset::TYPE_OF_LOADER] = UNDEFINED_LOADER;
    zero_page[offset::LOADFLAGS] = LOADED_HIGH;
    zero_page[offset::CODE32_START..offset::RAMDISK_IMAGE]
        .copy_from_slice(&kernel_base.to_le_bytes());
    zero_page[offset::RAMDISK_IMAGE..offset::RAMDISK_SIZE]
        .copy_from_slice(&initrd_start.to_le_bytes());
    zero_page[offset::RAMDISK_SIZE..offset::RAMDISK_END]
        .copy_from_slice(&initrd_size.to_le_bytes());
    zero_page[offset::RAMDISK_END..offset::CMD_LINE_PTR].fill(0);
    zero_page[offset::CMD_LINE_PTR..offset::INITRD_ADDR_MAX]
        .copy_from_slice(&COMMAND_POINTER.to_le_bytes());
    zero_page[offset::HARDWARE_SUBARCH..offset::PAYLOAD_OFFSET].fill(0);
    zero_page[offset::SETUP_DATA..offset::PREF_ADDRESS]
        .copy_from_slice(&SETUP_DATA_PAGE.to_le_bytes());
    setup_page.fill(0);
    setup_page[setup_data::KIND..setup_data::LENGTH]
        .copy_from_slice(&setup_data::RNG_SEED.to_le_bytes());
    setup_page[setup_data::LENGTH..setup_data::PAYLOAD]
        .copy_from_slice(&(RNG_SEED_BYTES as u32).to_le_bytes());
    setup_page[setup_data::PAYLOAD..setup_data::PAYLOAD + RNG_SEED_BYTES].copy_from_slice(rng_seed);
    if let Some(tables) = acpi {
        zero_page[offset::ACPI_RSDP_ADDR..offset::ACPI_RSDP_ADDR + size_of::<u64>()]
            .copy_from_slice(&tables.root_pointer.to_le_bytes());
    }
    write_e820(zero_page, ram_bytes, acpi.map(|tables| &tables.reserved));

    Ok(StagedBoot {
        protocol: image.protocol,
        kernel,
        initrd,
        ram_bytes,
    })
}

fn write_e820(zero_page: &mut [u8; BOOT_PAGE_BYTES], ram_bytes: u64, acpi: Option<&Range<u64>>) {
    let mut count = 0;
    let mut push = |start: u64, end: u64, kind: u32| {
        if start == end {
            return;
        }
        let at = offset::E820_TABLE + usize::from(count) * e820::BYTES;
        let entry = &mut zero_page[at..at + e820::BYTES];
        entry[e820::ADDRESS..e820::SIZE].copy_from_slice(&start.to_le_bytes());
        entry[e820::SIZE..e820::KIND].copy_from_slice(&(end - start).to_le_bytes());
        entry[e820::KIND..].copy_from_slice(&kind.to_le_bytes());
        count += 1;
    };
    for (start, end, kind) in [
        (0, layout::END, e820::RESERVED),
        (layout::END, LEGACY_HOLE, e820::RAM),
        (LEGACY_HOLE, HIGH_MEMORY, e820::RESERVED),
        (HIGH_MEMORY, ram_bytes, e820::RAM),
    ] {
        match acpi {
            Some(tables) if kind == e820::RAM && start <= tables.start && tables.end <= end => {
                push(start, tables.start, kind);
                push(tables.start, tables.end, e820::RESERVED);
                push(tables.end, end, kind);
            }
            _ => push(start, end, kind),
        }
    }
    zero_page[offset::E820_ENTRIES] = count;
}
