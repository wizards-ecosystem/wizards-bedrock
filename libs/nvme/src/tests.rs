use super::*;

#[test]
fn a_transfer_never_crosses_or_wraps_its_namespace() {
    let last = BlockTransfer::new(9, 1, 10, 512, 512).expect("the final block");
    assert_eq!(last.lba(), 9);
    assert_eq!(last.bytes(), 512);
    assert_eq!(
        BlockTransfer::new(9, 2, 10, 512, 1024),
        Err(TransferError::OutsideNamespace)
    );
    assert_eq!(
        BlockTransfer::new(u64::MAX, 1, u64::MAX, 1, 1),
        Err(TransferError::OutsideNamespace)
    );
    assert_eq!(
        BlockTransfer::new(0, 1, 0, 1, 1),
        Err(TransferError::OutsideNamespace)
    );
}

#[test]
fn scratch_writes_cover_only_the_provisioned_extent() {
    let flush = Command::flush(5, 1).unwrap().to_bytes();
    assert_eq!(flush[0], 0x00);
    assert_eq!(flush[4], 1);
    assert!(flush[8..].iter().all(|byte| *byte == 0));
    for geometry in [512, 4096] {
        let mbr = StorePartition::mbr(geometry).unwrap();
        let blocks = STORE_SCRATCH_BYTES / u64::from(geometry);
        let partition = StorePartition::parse(&mbr, blocks, geometry).unwrap();
        assert!(StorePartition::parse(&mbr, blocks + 1, geometry).is_none());
        let mut overlapping = mbr;
        overlapping[462..478].copy_from_slice(&mbr[446..462]);
        assert!(StorePartition::parse(&overlapping, blocks, geometry).is_none());

        let last = partition.blocks(4096) - 1;
        let transfer = partition.transfer(last, 4096).unwrap();
        assert_eq!(
            (transfer.lba() + 4096 / u64::from(geometry)) * u64::from(geometry),
            15 * 1024 * 1024
        );
        assert_eq!(
            partition.transfer(last + 1, 4096),
            Err(TransferError::OutsideNamespace)
        );
        assert_eq!(
            partition.transfer(u64::MAX, 4096),
            Err(TransferError::OutsideNamespace)
        );
        let write = Command::write(5, 1, 0x1000, 4096, transfer, None)
            .unwrap()
            .to_bytes();
        assert_eq!(write[0], 0x01);
        assert_eq!(write[48], (4096 / geometry - 1) as u8);
    }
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

#[test]
fn a_batch_accepts_out_of_order_completions_once_across_wrap() {
    let start = u16::MAX - 3;
    let mut batch = ReadBatch::new(Capacity::new(33).unwrap(), 32, start, 5).unwrap();
    let mut bytes = [0; COMPLETION_ENTRY_BYTES];
    bytes[8..10].copy_from_slice(&31_u16.to_le_bytes());
    bytes[10..12].copy_from_slice(&5_u16.to_le_bytes());
    bytes[12..14].copy_from_slice(&start.wrapping_add(31).to_le_bytes());
    bytes[14] = 1;
    let mut entry = Completion::from_bytes(bytes);
    let mut wrong_head = entry;
    wrong_head.submission_head = 32;
    assert!(!batch.accept(wrong_head));
    let mut wrong_queue = entry;
    wrong_queue.submission_queue = 4;
    assert!(!batch.accept(wrong_queue));
    assert!(batch.accept(entry));
    assert!(!batch.accept(entry));
    assert!(!batch.complete());
    for index in (0..31).rev() {
        entry.id = start.wrapping_add(index);
        assert!(batch.accept(entry));
    }
    assert!(batch.complete());
    assert_eq!(batch.tail(), 31);
}
