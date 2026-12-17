use super::{HEADER_BYTES, ImageError, KernelImage, LoadPlan};

const MIB: u64 = 1 << 20;
const SETUP: u64 = 5 * 512;
const PROTECTED: u64 = 1024;

fn header() -> [u8; HEADER_BYTES] {
    let mut h = [0; HEADER_BYTES];
    h[0x1f4..0x1f8].copy_from_slice(&64u32.to_le_bytes());
    h[0x1fe..0x206].copy_from_slice(b"\x55\xaa\xeb\x6aHdrS");
    h[0x206..0x208].copy_from_slice(&0x020cu16.to_le_bytes());
    h[0x211] = 1;
    h[0x230..0x234].copy_from_slice(&(2u32 << 20).to_le_bytes());
    h[0x234] = 1;
    h[0x236] = 1;
    h[0x258..0x260].copy_from_slice(&(16 * MIB).to_le_bytes());
    h[0x260..0x264].copy_from_slice(&(8u32 << 20).to_le_bytes());
    h
}

#[test]
fn plans_exact_copy_without_trailer_and_reserves_decompression_space() -> Result<(), ImageError> {
    let image = KernelImage::parse(&header(), SETUP + PROTECTED + 8192)?;
    assert_eq!(image.protocol(), 0x020c, "protocol");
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
    h[0x1f1] = 2;
    let file_bytes = 3 * 512 + PROTECTED;
    assert_eq!(
        KernelImage::parse(&h, file_bytes - 1),
        Err(ImageError::InvalidProtectedImage),
        "truncated protected body"
    );
    h[0x1f4..0x1f8].copy_from_slice(&32u32.to_le_bytes());
    assert_eq!(
        KernelImage::parse(&h, file_bytes),
        Err(ImageError::InvalidProtectedImage),
        "entry on the exclusive end is outside"
    );
}

#[test]
fn rejects_undeclared_fields_and_unsupported_images() {
    for (offset, value, expected) in [
        (0x1fe, 0, ImageError::BadSignature),
        (0x202, 0, ImageError::BadSignature),
        (0x200, 0, ImageError::ShortDeclaredHeader),
        (0x201, 0x20, ImageError::ShortDeclaredHeader),
        (0x201, 0xff, ImageError::ShortDeclaredHeader),
        (0x206, 0x0b, ImageError::UnsupportedProtocol),
        (0x211, 0, ImageError::NotHighLoaded64Bit),
        (0x236, 0, ImageError::NotHighLoaded64Bit),
        (0x234, 0, ImageError::NotRelocatable),
        (0x230, 3, ImageError::InvalidAlignment),
        (0x262, 0, ImageError::InvalidInitWindow),
    ] {
        let mut h = header();
        h[offset] = value;
        assert_eq!(
            KernelImage::parse(&h, SETUP + PROTECTED),
            Err(expected),
            "field at {offset:#x}"
        );
    }
    let mut short_init = header();
    short_init[0x260..0x264].copy_from_slice(&1023u32.to_le_bytes());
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
        h[0x258..0x260].copy_from_slice(&pref.to_le_bytes());
        assert_eq!(
            KernelImage::parse(&h, SETUP + PROTECTED)?.place(MIB..u64::MAX),
            Err(ImageError::NoPlacement),
            "unusable preferred address {pref:#x}"
        );
    }
    Ok(())
}

#[test]
fn stages_guest_owned_boot_pages_without_partial_writes() -> Result<(), super::BootError> {
    use super::{BOOT_PAGE_BYTES, BootError, STAGING_PREFIX_BYTES, field, stage_boot};

    let mut prefix = [0; STAGING_PREFIX_BYTES];
    prefix[..HEADER_BYTES].copy_from_slice(&header());
    prefix[0x206..0x208].copy_from_slice(&0x020fu16.to_le_bytes());
    prefix[0x238..0x23c].copy_from_slice(&16u32.to_le_bytes());
    for range in [
        0xc0..0xcc,
        0x208..0x20c,
        0x218..0x228,
        0x240..0x248,
        0x250..0x258,
    ] {
        prefix[range].fill(0xff);
    }
    prefix[0x1ef] = 0xff;
    prefix[0x211] = 0xe3;

    let mut params = [0xaa; BOOT_PAGE_BYTES];
    let mut command = [0x55; BOOT_PAGE_BYTES];
    for (bytes, text, refusal) in [
        (&prefix[..], &b"x\0y"[..], BootError::InvalidCommandLine),
        (
            &prefix[..],
            &b"01234567890123456"[..],
            BootError::InvalidCommandLine,
        ),
        (
            &prefix[..HEADER_BYTES],
            &b"ok"[..],
            BootError::TruncatedSetupHeader,
        ),
    ] {
        let result = stage_boot(
            bytes,
            SETUP + PROTECTED,
            32 * MIB,
            text,
            &mut params,
            &mut command,
        );
        assert_eq!(result, Err(refusal), "malformed inputs fail closed");
    }
    assert_eq!(
        stage_boot(
            &prefix,
            SETUP + PROTECTED,
            (3 << 30) + 4096,
            b"ok",
            &mut params,
            &mut command
        ),
        Err(BootError::InvalidRam),
        "refuse guest RAM that reaches the reserved high address space"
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
    let plan = stage_boot(
        &prefix,
        SETUP + PROTECTED,
        32 * MIB,
        text,
        &mut params,
        &mut command,
    )?;
    let entry = plan.entry64();
    assert_eq!(entry.rip, 16 * MIB + 0x200);
    assert_eq!(entry.rsi, 0x1000);
    assert_eq!(super::Entry64::RFLAGS, 2);
    let gdt = super::Entry64::gdt_bytes();
    assert_eq!(super::Entry64::GDTR_BASE, plan.command_line.end);
    assert_eq!(usize::from(super::Entry64::GDTR_LIMIT) + 1, gdt.len());
    assert_eq!(gdt[..16], [0; 16]);
    assert_eq!(
        field::<8>(gdt, usize::from(super::Entry64::CS)),
        [0xff, 0xff, 0, 0, 0, 0x9b, 0xaf, 0],
    );
    assert_eq!(
        field::<8>(gdt, usize::from(super::Entry64::DATA_SELECTOR)),
        [0xff, 0xff, 0, 0, 0, 0x93, 0xcf, 0],
    );
    assert_eq!(plan.parameters, 0x1000..0x2000, "whole parameter page");
    assert_eq!(plan.command_line, 0x2000..0x3000, "whole command page");
    assert_eq!(
        plan.kernel.entry,
        16 * MIB + 0x200,
        "entry is distinct from load base"
    );
    assert_eq!(
        params[0x214..0x218],
        (16u32 << 20).to_le_bytes(),
        "code32_start"
    );
    assert_eq!(
        params[0x228..0x22c],
        0x2000u32.to_le_bytes(),
        "command pointer"
    );
    assert_eq!(params[0x210..0x212], [0xff, 1], "normalized loader flags");
    for range in [
        0x1ef..0x1f0,
        0xc0..0xcc,
        0x208..0x20c,
        0x218..0x228,
        0x240..0x248,
        0x250..0x258,
    ] {
        assert!(
            params[range].iter().all(|&byte| byte == 0),
            "no stale pointer or sentinel"
        );
    }
    assert_eq!(&command[..text.len()], text, "command bytes");
    assert!(
        command[text.len()..].iter().all(|&byte| byte == 0),
        "whole command-page padding is zero"
    );

    assert_eq!(params[0x1e8], 4, "E820 count");
    for (index, expected) in [
        (0, 0xc000, 2),
        (0xc000, 0x94000, 1),
        (0xa0000, 0x60000, 2),
        (MIB, 31 * MIB, 1),
    ]
    .into_iter()
    .enumerate()
    {
        let entry = 0x2d0 + index * 20;
        let actual = (
            u64::from_le_bytes(field(&params, entry)),
            u64::from_le_bytes(field(&params, entry + 8)),
            u32::from_le_bytes(field(&params, entry + 16)),
        );
        assert_eq!(actual, expected, "E820 entry {index}");
    }

    prefix[0x206..0x208].copy_from_slice(&0x020eu16.to_le_bytes());
    assert_eq!(
        stage_boot(
            &prefix,
            SETUP + PROTECTED,
            32 * MIB,
            b"ok",
            &mut params,
            &mut command
        ),
        Err(BootError::UnsupportedHeader),
        "the burnt 2.14 protocol does not admit a longer setup header"
    );
    prefix[0x201] = 0x66;
    stage_boot(
        &prefix[..0x268],
        SETUP + PROTECTED,
        32 * MIB,
        b"ok",
        &mut params,
        &mut command,
    )?;
    Ok(())
}

#[test]
fn identity_runs_cover_boot_pages_and_exact_kernel_window() -> Result<(), super::BootError> {
    use super::{BOOT_PAGE_BYTES, STAGING_PREFIX_BYTES, stage_boot};

    let mut prefix = [0; STAGING_PREFIX_BYTES];
    prefix[..HEADER_BYTES].copy_from_slice(&header());
    prefix[0x201] = 0x66;
    prefix[0x230..0x234].copy_from_slice(&4096u32.to_le_bytes());
    prefix[0x258..0x260].copy_from_slice(&(16 * MIB + 1).to_le_bytes());
    prefix[0x260..0x264].copy_from_slice(&((5u32 << 20) + 17).to_le_bytes());

    let plan = stage_boot(
        &prefix,
        SETUP + PROTECTED,
        32 * MIB,
        b"",
        &mut [0; BOOT_PAGE_BYTES],
        &mut [0; BOOT_PAGE_BYTES],
    )?;
    let actual = plan.identity_runs().map(|run| (run.bytes, run.page_bytes));
    assert!(
        actual.eq([
            (0x1000..0xc000, 4096),
            (16 * MIB + 4096..18 * MIB, 4096),
            (18 * MIB..20 * MIB, 2 * MIB),
            (20 * MIB..21 * MIB + 8192, 4096),
        ]),
        "no alias, hole or extra huge-page mapping"
    );
    Ok(())
}

fn walk_boot_tables(
    tables: &[[u8; super::BOOT_PAGE_BYTES]; super::IDENTITY_TABLE_PAGES],
    address: u64,
) -> Option<(u64, u64)> {
    let root = super::Entry64::CR3;
    let mut table_address = root;
    for shift in [39, 30, 21, 12] {
        let table_offset = table_address.checked_sub(root)?;
        let table = tables.get((table_offset / 4096) as usize)?;
        let slot = ((address >> shift) & 511) as usize;
        let value = u64::from_le_bytes(super::field(table, slot * 8));
        if value & 1 == 0 {
            return None;
        }
        assert_eq!(value & 7, 3, "present, writable, supervisor only");
        let pointer = value & 0x000f_ffff_ffff_f000;
        if shift == 12 || (shift == 21 && value & 128 != 0) {
            let size = 1 << shift;
            assert_eq!(pointer % size, 0);
            return Some((pointer + address % size, size));
        }
        assert_eq!(value & 128, 0, "only 2 MiB leaves use PS");
        table_address = pointer;
    }
    None
}

#[test]
fn materializes_only_the_requested_boot_translations() -> Result<(), super::BootError> {
    use super::{BOOT_PAGE_BYTES, IDENTITY_TABLE_PAGES, STAGING_PREFIX_BYTES, stage_boot};

    let mut prefix = [0; STAGING_PREFIX_BYTES];
    prefix[..HEADER_BYTES].copy_from_slice(&header());
    prefix[0x201] = 0x66;
    prefix[0x230..0x234].copy_from_slice(&4096u32.to_le_bytes());
    let mut tables = [[0xff; BOOT_PAGE_BYTES]; IDENTITY_TABLE_PAGES];
    for (preferred, length) in [
        (MIB, 5 * MIB + 17),
        ((1 << 30) - 4096, 5 * MIB + 17),
        (3 * (1 << 30) - 2 * MIB, 2 * MIB),
    ] {
        prefix[0x258..0x260].copy_from_slice(&preferred.to_le_bytes());
        prefix[0x260..0x264].copy_from_slice(&(length as u32).to_le_bytes());
        let stage = stage_boot(
            &prefix,
            SETUP + PROTECTED,
            3 << 30,
            b"",
            &mut [0; BOOT_PAGE_BYTES],
            &mut [0; BOOT_PAGE_BYTES],
        )?;
        stage.write_identity_tables(&mut tables);
        for address in [0x1000, 0x2fff, 0x3000, 0x4000, 0xbfff] {
            assert_eq!(walk_boot_tables(&tables, address), Some((address, 4096)));
        }
        let end = (preferred + length).next_multiple_of(4096);
        let first_large = preferred.next_multiple_of(2 * MIB);
        let last_large = end / (2 * MIB) * (2 * MIB);
        for address in (preferred..end).step_by(4096) {
            let size = if (first_large..last_large).contains(&address) {
                2 * MIB
            } else {
                4096
            };
            assert_eq!(
                walk_boot_tables(&tables, address + 1),
                Some((address + 1, size))
            );
        }
        for address in [0, 0xc000, preferred - 1, end] {
            assert_eq!(walk_boot_tables(&tables, address), None);
        }
    }
    Ok(())
}

#[test]
fn loads_only_the_declared_bytes_into_guest_ram() -> Result<(), super::BootError> {
    extern crate std;

    use super::{BOOT_PAGE_BYTES, BootError, Entry64, IDENTITY_TABLE_PAGES, field, load_guest};

    let start = SETUP as usize;
    let end = start + PROTECTED as usize;
    let base = MIB as usize;
    let mut image = std::vec![0; end + 64];
    image[..HEADER_BYTES].copy_from_slice(&header());
    image[0x201] = 0x66;
    image[0x230..0x234].copy_from_slice(&4096u32.to_le_bytes());
    image[0x238..0x23c].copy_from_slice(&32u32.to_le_bytes());
    image[0x258..0x260].copy_from_slice(&MIB.to_le_bytes());
    image[0x260..0x264].copy_from_slice(&4096u32.to_le_bytes());
    image[start..end].fill(0xa5);
    image[end..].fill(0xfa);
    let mut guest = std::vec![0xcc; base * 2];
    assert!(load_guest(&image[..end - 1], b"ok", &mut guest).is_err());
    assert!(load_guest(&image, b"bad\0arg", &mut guest).is_err());
    assert!(load_guest(&image, b"ok", &mut guest[..base + 1]).is_err());
    assert!(guest.iter().all(|&b| b == 0xcc));

    let plan = load_guest(&image, b"console=ttyS0", &mut guest)?;
    assert_eq!(plan.entry64().rip, MIB + 0x200);
    assert_eq!(plan.entry64().rsi, 0x1000);
    assert_eq!(u32::from_le_bytes(field(&guest, 0x1000 + 0x228)), 0x2000);
    assert_eq!(&guest[0x2000..0x200d], b"console=ttyS0");
    assert!(guest[0x200d..0x3000].iter().all(|&b| b == 0));
    let gdt = Entry64::gdt_bytes();
    assert_eq!(&guest[0x3000..0x3000 + gdt.len()], gdt);
    assert!(guest[0x3000 + gdt.len()..0x4000].iter().all(|&b| b == 0));
    let (pages, _) = guest[Entry64::CR3 as usize..].as_chunks::<BOOT_PAGE_BYTES>();
    let tables = pages
        .first_chunk::<IDENTITY_TABLE_PAGES>()
        .ok_or(BootError::InvalidRam)?;
    assert_eq!(walk_boot_tables(tables, MIB + 1), Some((MIB + 1, 4096)));
    assert_eq!(walk_boot_tables(tables, 0xc000), None);
    assert_eq!(&guest[base..base + PROTECTED as usize], &image[start..end]);
    assert!(
        guest[base + PROTECTED as usize..base + 4096]
            .iter()
            .all(|&b| b == 0)
    );
    for untouched in [0..0x1000, 0xc000..base, base + 4096..guest.len()] {
        assert!(guest[untouched].iter().all(|&b| b == 0xcc));
    }
    Ok(())
}

#[test]
fn fills_independent_guest_frames_before_mapping() -> Result<(), super::BootError> {
    extern crate std;

    use super::{BOOT_PAGE_BYTES, BOOTSTRAP_PAGES, BootError, GuestImagePages, load_guest};

    let ram = 2 * MIB;
    let preferred = MIB + BOOT_PAGE_BYTES as u64 - 16;
    let end = (SETUP + PROTECTED) as usize;
    let mut image = std::vec![0; end + 32];
    image[..HEADER_BYTES].copy_from_slice(&header());
    image[0x201] = 0x66;
    image[0x230..0x234].copy_from_slice(&16u32.to_le_bytes());
    image[0x238..0x23c].copy_from_slice(&32u32.to_le_bytes());
    image[0x258..0x260].copy_from_slice(&preferred.to_le_bytes());
    image[0x260..0x264].copy_from_slice(&8192u32.to_le_bytes());
    image[SETUP as usize..end].fill(0x71);
    image[end..].fill(0xaa);

    let mut scratch = [[0xcc; BOOT_PAGE_BYTES]; BOOTSTRAP_PAGES];
    assert!(matches!(
        GuestImagePages::prepare(&image, b"ok", ram, ram - 1, &mut scratch),
        Err(BootError::BackingTooSmall)
    ));
    assert!(GuestImagePages::prepare(&image[..end - 1], b"ok", ram, ram, &mut scratch).is_err());
    assert!(scratch.as_flattened().iter().all(|&byte| byte == 0xcc));

    let mut reference = std::vec![0; ram as usize];
    let expected = load_guest(&image, b"ok", &mut reference)?;
    let pages = GuestImagePages::prepare(&image, b"ok", ram, ram, &mut scratch)?;
    assert_eq!(pages.ram_bytes(), ram);
    assert_eq!(pages.boot(), &expected);
    let mut frame = [0xa5; BOOT_PAGE_BYTES];
    for invalid in [1, ram, u64::MAX] {
        assert!(!pages.fill_page(invalid, &mut frame));
    }
    assert!(frame.iter().all(|&byte| byte == 0xa5));
    for (index, expected) in reference.chunks_exact(BOOT_PAGE_BYTES).enumerate().rev() {
        frame.fill(0xa5);
        assert!(pages.fill_page((index * BOOT_PAGE_BYTES) as u64, &mut frame));
        assert_eq!(frame.as_slice(), expected);
    }
    Ok(())
}
