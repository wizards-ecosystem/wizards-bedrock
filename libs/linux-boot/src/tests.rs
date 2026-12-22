use crate::{
    AcpiTables, BOOT_PAGE_BYTES, BootError, BootPages, BootRequest, Entry64, HEADER_BYTES,
    IDENTITY_TABLE_PAGES, ImageError, KernelImage, LoadPlan, RNG_SEED_BYTES, STAGING_PREFIX_BYTES,
    StagedBoot, field, offset, stage_boot,
};

const MIB: u64 = 1 << 20;
const SETUP: u64 = 5 * 512;
const PROTECTED: u64 = 1024;

fn put(bytes: &mut [u8], at: usize, value: &[u8]) {
    bytes[at..at + value.len()].copy_from_slice(value);
}

fn header() -> [u8; HEADER_BYTES] {
    let mut h = [0; HEADER_BYTES];
    put(&mut h, offset::SYSSIZE, &64u32.to_le_bytes());
    put(&mut h, offset::BOOT_FLAG, &[0x55, 0xaa]);
    put(&mut h, offset::JUMP, &[0xeb, 0x6a]);
    put(&mut h, offset::HEADER, b"HdrS");
    put(&mut h, offset::VERSION, &0x020fu16.to_le_bytes());
    h[offset::LOADFLAGS] = 1;
    put(
        &mut h,
        offset::KERNEL_ALIGNMENT,
        &(2u32 << 20).to_le_bytes(),
    );
    h[offset::RELOCATABLE_KERNEL] = 1;
    h[offset::XLOADFLAGS] = 1;
    put(&mut h, offset::PREF_ADDRESS, &(16 * MIB).to_le_bytes());
    put(&mut h, offset::INIT_SIZE, &(8u32 << 20).to_le_bytes());
    put(
        &mut h,
        offset::INITRD_ADDR_MAX,
        &0x7fff_ffffu32.to_le_bytes(),
    );
    h
}

const SEED: [u8; RNG_SEED_BYTES] = [0x5e; RNG_SEED_BYTES];

fn request<'a>(prefix: &'a [u8], ram_bytes: u64, command_line: &'a [u8]) -> BootRequest<'a> {
    BootRequest {
        prefix,
        file_bytes: SETUP + PROTECTED,
        ram_bytes,
        command_line,
        initrd_bytes: 0,
        acpi: None,
        rng_seed: &SEED,
    }
}

fn staging_prefix() -> [u8; STAGING_PREFIX_BYTES] {
    let mut prefix = [0; STAGING_PREFIX_BYTES];
    prefix[..HEADER_BYTES].copy_from_slice(&header());
    prefix
}

#[test]
fn plans_exact_copy_without_trailer_and_reserves_decompression_space() -> Result<(), ImageError> {
    let image = KernelImage::parse(&header(), SETUP + PROTECTED + 8192)?;
    assert_eq!(
        image.place(MIB..24 * MIB)?,
        LoadPlan {
            file: SETUP..SETUP + PROTECTED,
            destination: 16 * MIB..16 * MIB + PROTECTED,
            reserved: 16 * MIB..24 * MIB,
            entry: 16 * MIB + 0x200,
        },
        "copy only the protected body; reserve its entire initialization window"
    );
    assert_eq!(
        image.place(17 * MIB..26 * MIB)?.reserved,
        18 * MIB..26 * MIB,
        "align up within the caller's RAM window"
    );
    assert_eq!(
        image.place(MIB..24 * MIB - 1),
        Err(ImageError::NoPlacement),
        "one missing byte is a refusal"
    );
    Ok(())
}

#[test]
fn requires_complete_body_and_64_bit_entry() {
    let mut h = header();
    h[offset::SETUP_SECTS] = 2;
    let file_bytes = 3 * 512 + PROTECTED;
    assert_eq!(
        KernelImage::parse(&h, file_bytes - 1),
        Err(ImageError::InvalidProtectedImage),
        "truncated protected body"
    );
    put(&mut h, offset::SYSSIZE, &32u32.to_le_bytes());
    assert_eq!(
        KernelImage::parse(&h, file_bytes),
        Err(ImageError::InvalidProtectedImage),
        "entry on the exclusive end is outside"
    );
}

#[test]
fn refuses_a_short_read_and_a_short_initialization_window() {
    let mut short_init = header();
    put(&mut short_init, offset::INIT_SIZE, &1023u32.to_le_bytes());
    assert_eq!(
        KernelImage::parse(&short_init, SETUP + PROTECTED),
        Err(ImageError::InvalidInitWindow),
        "a 1024-byte body cannot start in a 1023-byte initialization window"
    );
    assert_eq!(
        KernelImage::parse(&header()[..HEADER_BYTES - 1], SETUP + PROTECTED),
        Err(ImageError::ShortHeader),
        "short read"
    );
}

#[test]
fn refuses_overflow_and_crossing_the_low_memory_boundary() -> Result<(), ImageError> {
    let mut h = header();
    for pref in [u64::MAX, (1 << 32) - 2 * MIB] {
        put(&mut h, offset::PREF_ADDRESS, &pref.to_le_bytes());
        assert_eq!(
            KernelImage::parse(&h, SETUP + PROTECTED)?.place(MIB..u64::MAX),
            Err(ImageError::NoPlacement),
            "unusable preferred address {pref:#x}"
        );
    }
    Ok(())
}

#[test]
fn refusals_write_nothing_and_staging_scrubs_stale_fields() -> Result<(), BootError> {
    let loader_fields = [
        offset::REALMODE_SWTCH..offset::START_SYS_SEG,
        offset::RAMDISK_IMAGE..offset::CMD_LINE_PTR,
        offset::HARDWARE_SUBARCH..offset::PAYLOAD_OFFSET,
    ];
    let mut prefix = staging_prefix();
    for range in loader_fields.clone() {
        prefix[range].fill(0xff);
    }
    put(&mut prefix, offset::CMDLINE_SIZE, &16u32.to_le_bytes());

    let mut params = [0xaa; BOOT_PAGE_BYTES];
    let mut command = [0x55; BOOT_PAGE_BYTES];
    let mut setup = [0x33; BOOT_PAGE_BYTES];
    let mut stage = |request: &BootRequest<'_>| {
        stage_boot(
            request,
            BootPages {
                parameters: &mut params,
                command_line: &mut command,
                setup_data: &mut setup,
            },
        )
    };
    let page_limit = [b'x'; BOOT_PAGE_BYTES];
    let whole = request(&prefix, 32 * MIB, b"ok");
    let mut wide = prefix;
    put(&mut wide, offset::CMDLINE_SIZE, &u32::MAX.to_le_bytes());
    let tables = |reserved, root_pointer| AcpiTables {
        reserved,
        root_pointer,
    };
    let over_kernel = tables(20 * MIB..20 * MIB + 4096, 20 * MIB);
    let root_past_end = tables(30 * MIB..30 * MIB + 4096, 30 * MIB + 4096 - 35);
    let across_hole = tables(0x9_f000..0xa_1000, 0x9_f000);
    let above_kernel = tables(24 * MIB..24 * MIB + 4096, 24 * MIB);
    for (request, refusal) in [
        (
            request(&prefix, 32 * MIB, b"x\0y"),
            BootError::InvalidCommandLine,
        ),
        (
            request(&prefix, 32 * MIB, b"01234567890123456"),
            BootError::InvalidCommandLine,
        ),
        (
            request(&wide, 32 * MIB, &page_limit),
            BootError::InvalidCommandLine,
        ),
        (
            request(&prefix[..HEADER_BYTES], 32 * MIB, b"ok"),
            BootError::TruncatedSetupHeader,
        ),
        (
            request(&prefix, (3 << 30) + 4096, b"ok"),
            BootError::InvalidRam,
        ),
        (
            BootRequest {
                acpi: Some(&over_kernel),
                ..whole
            },
            BootError::InvalidAcpiTables,
        ),
        (
            BootRequest {
                acpi: Some(&root_past_end),
                ..whole
            },
            BootError::InvalidAcpiTables,
        ),
        (
            BootRequest {
                acpi: Some(&across_hole),
                ..whole
            },
            BootError::InvalidAcpiTables,
        ),
        (
            BootRequest {
                initrd_bytes: 8 * MIB + 1,
                ..whole
            },
            BootError::NoInitrdPlacement,
        ),
        (
            BootRequest {
                initrd_bytes: 8 * MIB,
                acpi: Some(&above_kernel),
                ..whole
            },
            BootError::NoInitrdPlacement,
        ),
    ] {
        assert_eq!(
            stage(&request),
            Err(refusal),
            "malformed inputs fail closed"
        );
    }
    assert!(
        params.iter().all(|&byte| byte == 0xaa),
        "parameter page unchanged"
    );
    assert!(
        command.iter().all(|&byte| byte == 0x55),
        "command page unchanged"
    );
    assert!(
        setup.iter().all(|&byte| byte == 0x33),
        "setup data page unchanged"
    );

    let text = b"console=ttyS0";
    stage_boot(
        &request(&prefix, 32 * MIB, text),
        BootPages {
            parameters: &mut params,
            command_line: &mut command,
            setup_data: &mut setup,
        },
    )?;
    for range in loader_fields {
        assert!(
            params[range].iter().all(|&byte| byte == 0),
            "no stale loader field"
        );
    }
    assert!(
        params[..offset::E820_ENTRIES]
            .iter()
            .chain(&params[offset::E820_ENTRIES + 1..offset::SETUP_SECTS])
            .all(|&byte| byte == 0),
        "no stale pointer or sentinel below the setup header"
    );
    assert_eq!(&command[..text.len()], text, "command bytes");
    assert!(
        command[text.len()..].iter().all(|&byte| byte == 0),
        "whole command-page padding is zero"
    );
    Ok(())
}

#[test]
fn places_the_initrd_high_and_describes_it_the_tables_and_the_seed() -> Result<(), BootError> {
    let mut prefix = staging_prefix();
    let mut params = [0; BOOT_PAGE_BYTES];
    let mut setup = [0xff; BOOT_PAGE_BYTES];
    let acpi = AcpiTables {
        reserved: 31 * MIB..31 * MIB + 0x2000,
        root_pointer: 31 * MIB + 0x40,
    };
    let mut stage = |prefix: &[u8], acpi| {
        stage_boot(
            &BootRequest {
                initrd_bytes: MIB + 1,
                acpi,
                ..request(prefix, 32 * MIB, b"")
            },
            BootPages {
                parameters: &mut params,
                command_line: &mut [0; BOOT_PAGE_BYTES],
                setup_data: &mut setup,
            },
        )
    };
    let top = 32 * MIB - 0x10_1000;
    assert_eq!(stage(&prefix, None)?.initrd().start, top, "top of RAM");
    put(
        &mut prefix,
        offset::INITRD_ADDR_MAX,
        &(28u32 << 20).wrapping_sub(1).to_le_bytes(),
    );
    assert_eq!(
        stage(&prefix, None)?.initrd().start,
        28 * MIB - 0x10_1000,
        "the last byte is at or below the image's limit"
    );
    put(&mut prefix, offset::INITRD_ADDR_MAX, &[0xff; 4]);
    let initrd = 31 * MIB - 0x10_1000;
    assert_eq!(
        stage(&prefix, Some(&acpi))?.initrd(),
        &(initrd..initrd + MIB + 1),
        "below the tables it would overlap"
    );

    let word = |page: &[u8], at| u64::from_le_bytes(field(page, at));
    assert_eq!(
        word(&params, offset::RAMDISK_IMAGE),
        initrd | (MIB + 1) << 32,
        "initrd address and size"
    );
    assert_eq!(word(&params, 0x70), acpi.root_pointer, "root pointer");
    let map: Vec<_> = (0..usize::from(params[offset::E820_ENTRIES]))
        .map(|index| {
            let entry = &params[offset::E820_TABLE + index * 20..];
            let start = word(entry, 0);
            (start, start + word(entry, 8), entry[16])
        })
        .collect();
    assert_eq!(
        map,
        [
            (0, 0xa000, 2),
            (0xa000, 0xa_0000, 1),
            (0xa_0000, MIB, 2),
            (MIB, 31 * MIB, 1),
            (31 * MIB, 31 * MIB + 0x2000, 2),
            (31 * MIB + 0x2000, 32 * MIB, 1),
        ],
        "the tables are carved out of RAM"
    );
    assert_eq!(
        word(&params, offset::SETUP_DATA),
        StagedBoot::SETUP_DATA.start,
        "setup data list head"
    );
    assert_eq!(word(&setup, 0), 0, "one node");
    assert_eq!(word(&setup, 8), 9 | 32 << 32, "seed type and length");
    assert_eq!(setup[16..48], SEED, "seed bytes");
    Ok(())
}

fn translate(tables: &[[u8; BOOT_PAGE_BYTES]; IDENTITY_TABLE_PAGES], address: u64) -> Option<u64> {
    let mut table = Entry64::CR3;
    for shift in [39, 30, 21] {
        let index = usize::try_from(table.checked_sub(Entry64::CR3)? / 0x1000).ok()?;
        let slot = usize::try_from((address >> shift) & 0x1ff).ok()?;
        let value = u64::from_le_bytes(field(tables.get(index)?, slot * 8));
        if value & 1 == 0 {
            return None;
        }
        assert_eq!(value & 7, 3, "present, writable, supervisor only");
        if shift == 21 {
            assert_ne!(value & 0x80, 0, "a directory entry is a 2 MiB leaf");
            return Some((value & 0x000f_ffff_ffe0_0000) + address % (2 * MIB));
        }
        assert_eq!(value & 0x80, 0, "upper levels link tables");
        table = value & 0x000f_ffff_ffff_f000;
    }
    None
}

#[test]
fn identity_maps_all_guest_ram_with_large_pages() -> Result<(), BootError> {
    let ram = (1 << 30) + 5 * MIB;
    let stage = stage_boot(
        &request(&staging_prefix(), ram, b""),
        BootPages {
            parameters: &mut [0; BOOT_PAGE_BYTES],
            command_line: &mut [0; BOOT_PAGE_BYTES],
            setup_data: &mut [0; BOOT_PAGE_BYTES],
        },
    )?;
    let mut tables = vec![[0xff; BOOT_PAGE_BYTES]; IDENTITY_TABLE_PAGES];
    let tables: &mut [[u8; BOOT_PAGE_BYTES]; IDENTITY_TABLE_PAGES] =
        tables.as_mut_slice().try_into().expect("five table pages");
    stage.write_identity_tables(tables);
    for address in [0, 0x40e, 0x9d000, stage.entry64().rip, ram - 1] {
        assert_eq!(
            translate(tables, address),
            Some(address),
            "{address:#x} maps to itself"
        );
    }
    let unmapped = ram.next_multiple_of(2 * MIB);
    assert_eq!(
        translate(tables, unmapped),
        None,
        "nothing past the rounded end of RAM"
    );
    Ok(())
}
