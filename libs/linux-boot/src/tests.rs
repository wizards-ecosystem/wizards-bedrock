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
