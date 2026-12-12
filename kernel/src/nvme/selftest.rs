use alloc::vec::Vec;

use pci_config::Address;
use wost::mm::{self, DmaSegment};
use x86_paging::PAGE_SIZE;

use nvme::{READ_BATCH, TransferError};

use super::{BringUpError, LANES, STORAGE, open_lane};

pub(crate) fn read_block_probe_for_test(lba: u64) -> Option<(usize, [u8; 8], [u8; 8])> {
    let mut held = STORAGE.lock();
    let controller = held.raw()?;
    let block = controller.block_bytes as usize;
    let data = controller.data.segment_mut();
    if !data.write_at(0, &[0; 8])
        || !data.write_at(block, &[0; 8])
        || controller.read_blocks(lba, 1).is_err()
    {
        return None;
    }
    let mut head = [0u8; 8];
    let mut beyond = [0u8; 8];
    let data = controller.data.segment();
    if !data.read_at(0, &mut head) || !data.read_at(block, &mut beyond) {
        return None;
    }
    Some((block, head, beyond))
}

pub(crate) fn read_limits_for_test() -> Option<(usize, usize)> {
    let mut locked = STORAGE.lock();
    let controller = locked.raw()?;
    controller.data.segment_mut().fill(0xA5).then_some((
        controller.block_bytes as usize,
        controller.transfer_bytes as usize,
    ))
}

pub(crate) fn read_commands_for_test() -> Option<u64> {
    STORAGE
        .lock()
        .raw()
        .map(|controller| controller.read_commands)
}

pub(crate) fn queue_entries_for_test() -> Option<u32> {
    STORAGE
        .lock()
        .raw()
        .map(|controller| controller.queue_entries())
}

pub(crate) fn timeout_quiesces_for_test() -> bool {
    if STORAGE
        .lock()
        .raw()
        .is_some_and(|controller| !controller.available_lanes.is_empty())
    {
        return lanes_reconnect_and_quiesce().unwrap_or(false);
    }
    time_out_primary()
}

fn time_out_primary() -> bool {
    let mut held = STORAGE.lock();
    let Some(controller) = held.raw() else {
        return false;
    };
    controller.a_timeout_quiesces_before_dma_returns()
}

fn lanes_reconnect_and_quiesce() -> Option<bool> {
    let queues = parked_queue_addresses()?;
    let width = READ_BATCH as u64;
    let grant = 1..(1 + 2 * width);
    let mut pages = lane_pages()?;
    if !matches!(
        open_lane(0, &mut pages, (u64::MAX - width)..u64::MAX),
        Err(BringUpError::InvalidTransfer(
            TransferError::OutsideNamespace
        ))
    ) || !unmapped(&pages)
    {
        return Some(false);
    }

    let mut initial = open_lane(0, &mut pages, grant.clone()).ok()?;
    let geometry = initial.block_bytes();
    let mut replacement = lane_pages()?;
    if !matches!(
        open_lane(0, &mut replacement, grant.clone()),
        Err(BringUpError::LaneBusy)
    ) || !unmapped(&replacement)
        || !matches!(
            initial.read_batch(grant.end - width + 1),
            Err(BringUpError::InvalidTransfer(
                TransferError::OutsideNamespace
            ))
        )
    {
        return Some(false);
    }
    for first in [1, 1 + width, 1] {
        initial.read_batch(first).ok()?;
        if !lane_data_matches(&pages, first, geometry) {
            return Some(false);
        }
    }
    initial.close(&mut pages).ok()?;
    if !unmapped(&pages) {
        return Some(false);
    }

    let mut reconnected = open_lane(0, &mut replacement, grant.clone()).ok()?;
    reconnected.read_batch(1 + width).ok()?;
    if !lane_data_matches(&replacement, 1 + width, geometry)
        || !lane_data_matches(&pages, 1, geometry)
    {
        return Some(false);
    }

    let mut peer_pages = lane_pages()?;
    let mut peer = open_lane(1, &mut peer_pages, grant.clone()).ok()?;
    peer.read_batch(1).ok()?;
    let timed_out = if geometry == 512 {
        matches!(reconnected.time_out(1), Err(BringUpError::Timeout))
    } else {
        time_out_primary()
    };
    let revoked = timed_out
        && matches!(peer.read_batch(1), Err(BringUpError::NotReady))
        && matches!(
            super::read_sector(0, &mut [0; fat32::SECTOR_BYTES]),
            Err(())
        )
        && reconnected.close(&mut replacement).is_ok()
        && super::readmit_for_grant(&grant).is_err()
        && peer.close(&mut peer_pages).is_ok()
        && unmapped(&replacement)
        && unmapped(&peer_pages)
        && matches!(
            open_lane(0, &mut replacement, grant.clone()),
            Err(BringUpError::NotReady)
        );
    crate::info!(
        "nvme: {geometry}-byte batch grant, wrap, reconnect, and timeout fencing: {revoked}"
    );
    if !revoked
        || parked_queue_addresses() != Some(queues)
        || super::readmit_for_grant(&grant).is_err()
        || parked_queue_addresses() != Some(queues)
    {
        return Some(false);
    }
    let mut fresh = open_lane(0, &mut replacement, grant.clone()).ok()?;
    fresh.read_batch(1).ok()?;
    let restored = lane_data_matches(&replacement, 1, geometry)
        && fresh.close(&mut replacement).is_ok()
        && unmapped(&replacement)
        && super::read_sector(0, &mut [0; fat32::SECTOR_BYTES]).is_ok();
    if !restored || !time_out_primary() {
        return Some(false);
    }
    // A different namespace must not inherit this controller's admitted grants.
    STORAGE.lock().raw()?.identity.as_mut()?[1][0] ^= 1;
    let refused = matches!(
        super::readmit_for_grant(&grant),
        Err(BringUpError::IdentityChanged)
    ) && super::readmit_for_grant(&grant).is_err()
        && super::read_sector(0, &mut [0; fat32::SECTOR_BYTES]).is_err()
        && STORAGE.lock().raw().is_some_and(|controller| {
            controller.dma.is_quiesced()
                && !controller.has_dma_mappings()
                && controller
                    .device
                    .as_ref()
                    .is_some_and(|device| device.verify_bus_master_fence().is_ok())
        });
    crate::info!(
        "nvme: {geometry}-byte controller recovered and refused changed identity: {refused}"
    );
    Some(refused)
}

fn parked_queue_addresses() -> Option<[(u64, u64); LANES + 2]> {
    let mut held = STORAGE.lock();
    let controller = held.raw()?;
    let mut addresses = [(0, 0); LANES + 2];
    addresses[0] = controller.admin.addresses().ok()?;
    addresses[1] = controller.io.as_ref()?.addresses().ok()?;
    for (index, address) in addresses[2..].iter_mut().enumerate() {
        *address = controller
            .available_lanes
            .get(index)?
            .as_ref()?
            .addresses()
            .ok()?;
    }
    Some(addresses)
}

fn lane_pages() -> Option<Vec<DmaSegment>> {
    let mut pages = Vec::new();
    pages.try_reserve_exact(READ_BATCH).ok()?;
    for _ in 0..READ_BATCH {
        pages.push(DmaSegment::zeroed(mm::allocate_contiguous(1, 1)?)?);
    }
    Some(pages)
}

fn unmapped(pages: &[DmaSegment]) -> bool {
    pages
        .iter()
        .all(|page| !page.has_mapping() && !page.is_retained())
}

fn lane_data_matches(pages: &[DmaSegment], first: u64, geometry: u32) -> bool {
    pages.iter().zip(first..).all(|(page, lba)| {
        let mut bytes = [0; size_of::<u64>()];
        let sector = lba * (u64::from(geometry) / fat32::SECTOR_BYTES as u64);
        page.read_at(0, &mut bytes) && u64::from_le_bytes(bytes) == 0x5749_5A44_0000_0000 | sector
    })
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct FenceWitness {
    pub(crate) completed: bool,
    pub(crate) unchanged: bool,
    pub(crate) faulted: bool,
}

fn cycle_dma_windows(function: Address) -> Option<()> {
    const WINDOWS: usize = 32;
    const WINDOW_PAGES: usize = 512;
    let mut scratch = Vec::new();
    scratch.try_reserve_exact(WINDOWS).ok()?;
    let mut installed = crate::iommu::installed();
    let mut space = installed.space(function)?;
    for _ in 0..WINDOWS {
        let mut page = DmaSegment::zeroed(mm::allocate_contiguous(1, WINDOW_PAGES)?)?;
        space.map_segment_for_device_write(&mut page).ok()?;
        space.unmap_segment(&mut page).ok()?;
        scratch.push(page);
    }
    {
        let (first, second) = scratch[..4].split_at_mut(2);
        space.map_segment_for_device_write(&mut second[1]).ok()?;
        if space.map_queue_blocks(&mut [first, second]).is_ok()
            || first
                .iter()
                .chain(&second[..1])
                .any(DmaSegment::has_mapping)
            || !second[1].has_mapping()
        {
            return None;
        }
        space.unmap_segment(&mut second[1]).ok()?;
        space.map_queue_blocks(&mut [first, second]).ok()?;
    }
    // A mixed batch must be refused before any of its valid mappings disappear.
    if space.unmap_segments(&mut scratch[..5]).is_ok()
        || !scratch[..4].iter().all(DmaSegment::has_mapping)
    {
        return None;
    }
    space.unmap_segments(&mut scratch[..4]).ok()?;
    unmapped(&scratch).then_some(())
}

pub(crate) fn unmapped_write_is_fenced_for_test() -> Option<FenceWitness> {
    const PATTERN: u8 = 0xA5;

    let mut held = STORAGE.lock();
    let controller = held.raw()?;
    cycle_dma_windows(controller.function)?;
    controller.read_blocks(0, 1).ok()?;
    if !controller.data.segment_mut().fill(PATTERN) {
        return None;
    }
    let page = controller.data.segment().address()?.get() & !(PAGE_SIZE - 1);
    let source = {
        let mut installed = crate::iommu::installed();
        let function = controller.function;
        installed.drain_requester_faults(function, |_| {})?;
        installed
            .space(function)?
            .unmap_segment(controller.data.segment_mut())
            .ok()?;
        (u16::from(function.bus()) << 8)
            | (u16::from(function.device()) << 3)
            | u16::from(function.function())
    };
    let result = controller.read_unmapped_for_test();

    let mut bytes = alloc::vec![0u8; controller.block_bytes as usize];
    if !controller.data.segment().read_at(0, &mut bytes) {
        return None;
    }
    let mut faulted = false;
    {
        let mut installed = crate::iommu::installed();
        installed.drain_requester_faults(controller.function, |fault| {
            faulted |= fault.source == source && fault.address == page && fault.write;
        })?;
        if !controller.dma.is_settled() {
            installed
                .space(controller.function)?
                .map_segment_for_device_write(controller.data.segment_mut())
                .ok()?;
        }
    }
    Some(FenceWitness {
        completed: matches!(result, Ok(()) | Err(BringUpError::Command(_))),
        unchanged: bytes.iter().all(|byte| *byte == PATTERN),
        faulted,
    })
}
