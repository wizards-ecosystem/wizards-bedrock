use alloc::vec::Vec;

use pci_config::Address;
use wost::mm::{self, DmaSegment};
use x86_paging::PAGE_SIZE;

use super::{BringUpError, CONTROLLER};

pub(crate) fn read_block_probe_for_test(lba: u64) -> Option<(usize, [u8; 8], [u8; 8])> {
    let mut held = CONTROLLER.lock();
    let controller = held.as_mut()?;
    let block = controller.block_bytes as usize;
    if !controller.data.fill(0) || controller.read_blocks(lba, 1).is_err() {
        return None;
    }
    let mut head = [0u8; 8];
    let mut beyond = [0u8; 8];
    if !controller.data.read_at(0, &mut head) || !controller.data.read_at(block, &mut beyond) {
        return None;
    }
    Some((block, head, beyond))
}

pub(crate) fn queue_entries_for_test() -> Option<u32> {
    CONTROLLER
        .lock()
        .as_ref()
        .map(super::Controller::queue_entries)
}

pub(crate) fn timeout_quiesces_for_test() -> bool {
    let mut held = CONTROLLER.lock();
    let Some(controller) = held.as_mut() else {
        return false;
    };
    controller.a_timeout_quiesces_before_dma_returns()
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
    Some(())
}

pub(crate) fn unmapped_write_is_fenced_for_test() -> Option<FenceWitness> {
    const PATTERN: u8 = 0xA5;

    let mut held = CONTROLLER.lock();
    let controller = held.as_mut()?;
    cycle_dma_windows(controller.function)?;
    controller.read_blocks(0, 1).ok()?;
    if !controller.data.fill(PATTERN) {
        return None;
    }
    let page = controller.data.address()?.get() & !(PAGE_SIZE - 1);
    let source = {
        let mut installed = crate::iommu::installed();
        let function = controller.function;
        installed.drain_requester_faults(function, |_| {})?;
        installed
            .space(function)?
            .unmap_segment(&mut controller.data)
            .ok()?;
        (u16::from(function.bus()) << 8)
            | (u16::from(function.device()) << 3)
            | u16::from(function.function())
    };
    let result = controller.read_unmapped_for_test();

    let mut bytes = alloc::vec![0u8; controller.block_bytes as usize];
    if !controller.data.read_at(0, &mut bytes) {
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
                .map_segment_for_device_write(&mut controller.data)
                .ok()?;
        }
    }
    Some(FenceWitness {
        completed: matches!(result, Ok(()) | Err(BringUpError::Command(_))),
        unchanged: bytes.iter().all(|byte| *byte == PATTERN),
        faulted,
    })
}
