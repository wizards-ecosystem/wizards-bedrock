use super::*;

#[test]
fn a_transfer_never_crosses_or_wraps_its_namespace() {
    let last = ReadTransfer::new(9, 1, 10, 512, 512).expect("the final block");
    assert_eq!(last.lba(), 9);
    assert_eq!(last.bytes(), 512);
    assert_eq!(
        ReadTransfer::new(9, 2, 10, 512, 1024),
        Err(TransferError::OutsideNamespace)
    );
    assert_eq!(
        ReadTransfer::new(u64::MAX, 1, u64::MAX, 1, 1),
        Err(TransferError::OutsideNamespace)
    );
    assert_eq!(
        ReadTransfer::new(0, 1, 0, 1, 1),
        Err(TransferError::OutsideNamespace)
    );
}

#[test]
fn extended_namespace_format_selects_its_own_block_size() {
    let mut identify = [0; NAMESPACE_IDENTIFY_BYTES];
    identify[0] = 8;
    identify[identify::FORMAT_COUNT] = 16;
    identify[identify::FORMATTED] = 0x20;
    identify[identify::LBA_FORMATS + 2] = 9;
    identify[identify::LBA_FORMATS + 16 * LBA_FORMAT_BYTES + 2] = 12;
    assert_eq!(Namespace::parse(&identify).unwrap().block_bytes(), 4096);
    identify[identify::FORMAT_COUNT] = 15;
    assert_eq!(
        Namespace::parse(&identify),
        Err(NamespaceError::FormatOutsideList {
            selected: 16,
            formats: 16,
        })
    );
}
