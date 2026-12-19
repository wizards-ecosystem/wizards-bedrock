use crate::{
    BOOT_PAGE_BYTES, BootError, Entry64, HEADER_BYTES, IDENTITY_TABLE_PAGES, ImageError,
    KernelImage, LoadPlan, STAGING_PREFIX_BYTES, field, offset, stage_boot,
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
    h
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
        offset::SETUP_DATA..offset::PREF_ADDRESS,
    ];
    let mut prefix = staging_prefix();
    for range in loader_fields.clone() {
        prefix[range].fill(0xff);
    }
    put(&mut prefix, offset::CMDLINE_SIZE, &16u32.to_le_bytes());

    let mut params = [0xaa; BOOT_PAGE_BYTES];
    let mut command = [0x55; BOOT_PAGE_BYTES];
    let page_limit = [b'x'; BOOT_PAGE_BYTES];
    for (bytes, ram, text, refusal) in [
        (
            &prefix[..],
            32 * MIB,
            &b"x\0y"[..],
            BootError::InvalidCommandLine,
        ),
        (
            &prefix[..],
            32 * MIB,
            &b"01234567890123456"[..],
            BootError::InvalidCommandLine,
        ),
        (
            &prefix[..HEADER_BYTES],
            32 * MIB,
            &b"ok"[..],
            BootError::TruncatedSetupHeader,
        ),
        (
            &prefix[..],
            (3 << 30) + 4096,
            &b"ok"[..],
            BootError::InvalidRam,
        ),
    ] {
        let result = stage_boot(
            bytes,
            SETUP + PROTECTED,
            ram,
            text,
            &mut params,
            &mut command,
        );
        assert_eq!(result, Err(refusal), "malformed inputs fail closed");
    }
    put(&mut prefix, offset::CMDLINE_SIZE, &u32::MAX.to_le_bytes());
    assert_eq!(
        stage_boot(
            &prefix,
            SETUP + PROTECTED,
            32 * MIB,
            &page_limit,
            &mut params,
            &mut command
        ),
        Err(BootError::InvalidCommandLine),
        "the command page keeps its terminating NUL whatever the image declares"
    );
    assert!(
        params.iter().all(|&byte| byte == 0xaa),
        "parameter page unchanged"
    );
    assert!(
        command.iter().all(|&byte| byte == 0x55),
        "command page unchanged"
    );

    let text = b"console=ttyS0";
    stage_boot(
        &prefix,
        SETUP + PROTECTED,
        32 * MIB,
        text,
        &mut params,
        &mut command,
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
        &staging_prefix(),
        SETUP + PROTECTED,
        ram,
        b"",
        &mut [0; BOOT_PAGE_BYTES],
        &mut [0; BOOT_PAGE_BYTES],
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
