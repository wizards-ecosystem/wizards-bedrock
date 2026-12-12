use crate::nvme;
use fat32::SECTOR_BYTES;

pub(super) fn a_block_read_returns_the_block_that_was_asked_for() -> bool {
    let Some(entries) = nvme::queue_entries_for_test() else {
        return false;
    };
    // One read past a full lap of the I/O queue, so its completion phase tag flips.
    let lap = (0..=entries).map(|turn| u64::from(turn % 8));
    let read = [0u64, 3, 1, 7].into_iter().chain(lap).all(|lba| {
        nvme::read_block_probe_for_test(lba).is_some_and(|(block, head, beyond)| {
            block >= SECTOR_BYTES
                && u64::from_le_bytes(head) == disk_signature(lba * (block / SECTOR_BYTES) as u64)
                && u64::from_le_bytes(beyond) == 0
        })
    });
    read && nvme::read_block_probe_for_test(u64::MAX).is_none()
        && a_read_crosses_dma_pages()
        && sequential_sectors_reuse_native_blocks()
}

fn a_read_crosses_dma_pages() -> bool {
    let Some((block, transfer)) = nvme::read_limits_for_test() else {
        return false;
    };
    let Some(last) = nvme::namespace_sectors().and_then(|count| count.checked_sub(1)) else {
        return false;
    };
    let mut outside = alloc::vec![0xA5; 2 * SECTOR_BYTES];
    if nvme::read_sectors(last, &mut outside).is_ok() || outside.iter().any(|byte| *byte != 0xA5) {
        return false;
    }
    let page = x86_paging::PAGE_SIZE as usize;
    [
        page + SECTOR_BYTES,
        2 * page + SECTOR_BYTES,
        transfer + 2 * SECTOR_BYTES,
    ]
    .into_iter()
    .all(|bytes| {
        let first = 1;
        // Force fresh DMA for each request so cached pages cannot hide a malformed PRP.
        if nvme::read_limits_for_test() != Some((block, transfer)) {
            return false;
        }
        let mut received = alloc::vec![0xA5; bytes];
        nvme::read_sectors(first, &mut received).is_ok()
            && received
                .chunks_exact(SECTOR_BYTES)
                .zip(first..)
                .all(|(chunk, sector)| matches_sector(chunk, sector))
    })
}

fn sequential_sectors_reuse_native_blocks() -> bool {
    let Some((block, _)) = nvme::read_limits_for_test() else {
        return false;
    };
    let Some(before) = nvme::read_commands_for_test() else {
        return false;
    };
    let per_block = (block / SECTOR_BYTES) as u64;
    let first = 16 * per_block;
    let count = 2 * per_block;
    let mut bytes = [0; SECTOR_BYTES];
    let read = (first..first + count).all(|sector| {
        nvme::read_sector(sector, &mut bytes).is_ok() && matches_sector(&bytes, sector)
    });
    let issued = nvme::read_commands_for_test().and_then(|now| now.checked_sub(before));
    let Some(issued) = issued else {
        return false;
    };
    crate::info!("nvme: {count} sequential FAT sectors issued {issued} native read commands");
    read && issued == 2
        && nvme::read_limits_for_test().is_some()
        && nvme::read_sector(first + count - 1, &mut bytes).is_ok()
        && matches_sector(&bytes, first + count - 1)
        && nvme::read_commands_for_test() == Some(before + issued + 1)
}

fn matches_sector(bytes: &[u8], sector: u64) -> bool {
    bytes[..8] == disk_signature(sector).to_le_bytes() && bytes[8..].iter().all(|byte| *byte == 0)
}

pub(super) fn a_device_write_into_an_unmapped_frame_faults_and_changes_nothing() -> bool {
    nvme::unmapped_write_is_fenced_for_test()
        .is_some_and(|witness| witness.completed && witness.unchanged && witness.faulted)
}

pub(super) fn an_nvme_timeout_quiesces_before_dma_memory_returns() -> bool {
    nvme::timeout_quiesces_for_test()
}

// The check disk signs each 512-byte sector before the FAT volume.
const fn disk_signature(sector: u64) -> u64 {
    0x5749_5A44_0000_0000 | sector
}
