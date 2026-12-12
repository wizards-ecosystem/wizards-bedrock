use alloc::vec::Vec;
use core::ops::Range;
use core::sync::atomic::{AtomicBool, Ordering, fence};

use nvme::{
    BlockTransfer, Capacity, Command, DmaState, Doorbell, PollLimit, READ_BATCH, ReadBatch,
    TransferError,
};
use wost::arch::current::vtd::DmaAccess;
use wost::mm::{DmaSegment, PhysicalAddress};
use x86_paging::PAGE_SIZE;

use super::{
    BringUpError, COMMAND_TIMEOUT_MS, Controller, IO_QUEUE, NAMESPACE, POLL_ATTEMPTS, QueuePair,
    STORAGE, clock_ns, write, write_submission,
};

pub(crate) const LANES: usize = 4;
pub(super) static QUIESCING: AtomicBool = AtomicBool::new(false);

impl Controller {
    pub(super) fn provision_lanes(&mut self) {
        let Some(capacity) = self.lane_capacity else {
            return;
        };
        if let Some(pairs) = reserve_pairs(capacity) {
            self.available_lanes = pairs;
        } else {
            crate::warn!("nvme: no memory for optional driver queues");
        }
    }
}

fn reserve_pairs(capacity: Capacity) -> Option<Vec<Option<QueuePair>>> {
    let mut pairs = Vec::new();
    pairs.try_reserve_exact(LANES).ok()?;
    for index in 0..LANES {
        let id = IO_QUEUE + 1 + index as u16;
        pairs.push(Some(QueuePair::new(id, capacity)?));
    }
    Some(pairs)
}

#[derive(Debug)]
#[must_use = "a lane must return its queues and revoke its client DMA mappings"]
pub(crate) struct Lane {
    function: pci_config::Address,
    queue: QueuePair,
    submission_doorbell: usize,
    completion_doorbell: usize,
    blocks: Range<u64>,
    block_bytes: u32,
    addresses: [u64; READ_BATCH],
    next_id: u16,
    flight: DmaState,
    #[cfg(feature = "selftest")]
    force_timeout: bool,
}

pub(crate) fn open_lane(
    index: usize,
    pages: &mut [DmaSegment],
    blocks: Range<u64>,
) -> Result<Lane, BringUpError> {
    if pages.len() != READ_BATCH || index >= LANES {
        return Err(BringUpError::QueueSize);
    }
    let mut addresses = [0; READ_BATCH];
    for (address, page) in addresses.iter_mut().zip(pages.iter()) {
        if page.len() != Some(PAGE_SIZE) || page.has_mapping() {
            return Err(BringUpError::Isolation);
        }
        *address = physical_address(page).ok_or(BringUpError::NoMemory)?;
    }
    let mut held = STORAGE.lock();
    let controller = held.raw().ok_or(BringUpError::NotReady)?;
    if controller.dma.is_settled() {
        return Err(BringUpError::NotReady);
    }
    if blocks
        .start
        .checked_add(READ_BATCH as u64)
        .is_none_or(|end| end > blocks.end)
        || blocks.end > controller.blocks
    {
        return Err(outside_grant());
    }
    let capacity = controller.lane_capacity.ok_or(BringUpError::QueueSize)?;
    if controller.leased_lanes & (1 << index) != 0 {
        return Err(BringUpError::LaneBusy);
    }
    let id = IO_QUEUE + 1 + index as u16;
    let submission_doorbell = nvme::doorbell(controller.capabilities, id, Doorbell::Submission)
        .ok_or(BringUpError::NotMapped)?;
    let completion_doorbell = nvme::doorbell(controller.capabilities, id, Doorbell::Completion)
        .ok_or(BringUpError::NotMapped)?;
    let pair = controller
        .available_lanes
        .get_mut(index)
        .ok_or(BringUpError::NoMemory)?
        .as_mut()
        .ok_or(BringUpError::NotReady)?;
    if pair.capacity != capacity {
        return Err(BringUpError::QueueSize);
    }
    if !pair.has_mappings() {
        let (submission, completion) = pair.addresses()?;
        let mapped = {
            let mut installed = crate::iommu::installed();
            let mut isolation = installed
                .space(controller.function)
                .ok_or(BringUpError::Isolation)?;
            pair.map_into(&mut isolation)
        };
        if !mapped {
            return controller.fail_controller(BringUpError::Isolation);
        }
        if let Err(reason) = controller.program_io_pair(id, capacity, submission, completion) {
            return controller.fail_controller(reason);
        }
    }
    let mapped = {
        let mut installed = crate::iommu::installed();
        let mut isolation = installed
            .space(controller.function)
            .ok_or(BringUpError::Isolation)?;
        isolation.map_segments(pages, |_| DmaAccess::Write)
    };
    if mapped.is_err() {
        if pages
            .iter()
            .any(|page| page.has_mapping() || page.is_retained())
        {
            return controller.fail_controller(BringUpError::Isolation);
        }
        return Err(BringUpError::Isolation);
    }
    let queue = controller.available_lanes[index]
        .take()
        .ok_or(BringUpError::NotReady)?;
    controller.leased_lanes |= 1 << index;
    Ok(Lane {
        function: controller.function,
        queue,
        submission_doorbell,
        completion_doorbell,
        blocks,
        block_bytes: controller.block_bytes,
        addresses,
        next_id: 0,
        flight: DmaState::idle(),
        #[cfg(feature = "selftest")]
        force_timeout: false,
    })
}

impl Lane {
    pub(crate) const fn block_bytes(&self) -> u32 {
        self.block_bytes
    }

    #[cfg(feature = "selftest")]
    pub(super) fn time_out(&mut self, first_lba: u64) -> Result<(), BringUpError> {
        self.force_timeout = true;
        self.read_batch(first_lba)
    }

    pub(crate) fn read_batch(&mut self, first_lba: u64) -> Result<(), BringUpError> {
        if first_lba < self.blocks.start
            || first_lba
                .checked_add(READ_BATCH as u64)
                .is_none_or(|end| end > self.blocks.end)
        {
            return Err(outside_grant());
        }
        let mut batch = ReadBatch::new(
            self.queue.capacity,
            self.queue.tail,
            self.next_id,
            self.queue.id,
        )
        .ok_or(BringUpError::QueueSize)?;
        if self.queue.submission_head != self.queue.tail || !self.flight.reserve() {
            return Err(BringUpError::NotReady);
        }
        let payer = crate::thread::service_payer();
        let staged = self
            .stage_batch(first_lba)
            .and_then(|()| self.publish(batch.tail()));
        if let Err(reason) = staged {
            if self.flight.cancel_unpublished() {
                return Err(reason);
            }
            return self.fail(reason);
        }
        self.queue.tail = batch.tail();
        if let Some(payer) = payer {
            crate::queue::charge_read(
                &payer,
                READ_BATCH as u64 * u64::from(self.block_bytes) / 512,
            );
        }
        let status = match self.drain(&mut batch) {
            Ok(status) => status,
            Err(reason) => return self.fail(reason),
        };
        assert!(
            self.flight.complete(),
            "the matching CQEs must complete the batch"
        );
        if let Err(reason) = self.acknowledge() {
            return self.fail(reason);
        }
        self.queue.submission_head = self.queue.tail;
        self.next_id = self.next_id.wrapping_add(READ_BATCH as u16);
        status.map_or(Ok(()), |status| Err(BringUpError::Command(status)))
    }

    fn stage_batch(&mut self, first_lba: u64) -> Result<(), BringUpError> {
        let mut slot = self.queue.tail;
        for (index, address) in self.addresses.into_iter().enumerate() {
            let transfer = BlockTransfer::new(
                first_lba + index as u64,
                1,
                self.blocks.end,
                u64::from(self.block_bytes),
                PAGE_SIZE,
            )
            .map_err(BringUpError::InvalidTransfer)?;
            let id = self.next_id.wrapping_add(index as u16);
            let command = Command::read(id, NAMESPACE, address, PAGE_SIZE, transfer, None)
                .ok_or(BringUpError::NotReady)?;
            self.queue.stage(slot, &command)?;
            slot = self
                .queue
                .capacity
                .next(slot)
                .ok_or(BringUpError::QueueSize)?;
        }
        Ok(())
    }

    fn publish(&mut self, tail: u32) -> Result<(), BringUpError> {
        let mut held = STORAGE.lock();
        let controller = active_controller(held.raw(), self.function)?;
        let registers = controller
            .registers
            .as_mut()
            .ok_or(BringUpError::NotMapped)?;
        fence(Ordering::Release);
        self.flight
            .publish_with(|publication| {
                write_submission(publication, registers, self.submission_doorbell, tail)
            })
            .ok_or(BringUpError::NotReady)?
    }

    fn drain(&mut self, batch: &mut ReadBatch) -> Result<Option<u16>, BringUpError> {
        let mut error = None;
        let mut limit = PollLimit::after_ms(clock_ns(), COMMAND_TIMEOUT_MS, POLL_ATTEMPTS);
        #[cfg(feature = "selftest")]
        if self.force_timeout {
            limit = PollLimit::Attempts(0);
        }
        // A ready burst contains at most READ_BATCH entries. Only empty polls can wait.
        while !QUIESCING.load(Ordering::Acquire) {
            if matches!(limit, PollLimit::Attempts(_)) && !limit.permit(None) {
                break;
            }
            let Some(entry) = self.queue.poll()? else {
                if matches!(limit, PollLimit::Deadline(_)) && !limit.permit(clock_ns()) {
                    break;
                }
                core::hint::spin_loop();
                continue;
            };
            if entry.phase != self.queue.phase || !batch.accept(entry) {
                return Err(BringUpError::UnexpectedCompletion {
                    queue: entry.submission_queue,
                    id: entry.id,
                    submission_head: entry.submission_head,
                });
            }
            if !entry.is_success() {
                error = Some(entry.status);
            }
            self.queue.advance_completion()?;
            if batch.complete() {
                if matches!(limit, PollLimit::Deadline(_)) && !limit.permit(clock_ns()) {
                    break;
                }
                return Ok(error);
            }
        }
        Err(BringUpError::Timeout)
    }

    fn acknowledge(&self) -> Result<(), BringUpError> {
        let mut held = STORAGE.lock();
        let controller = active_controller(held.raw(), self.function)?;
        let registers = controller
            .registers
            .as_mut()
            .ok_or(BringUpError::NotMapped)?;
        write(
            registers,
            self.completion_doorbell,
            self.queue.completion_head,
        )
    }

    fn fail(&mut self, reason: BringUpError) -> Result<(), BringUpError> {
        self.flight.close();
        let mut held = STORAGE.lock();
        let controller = active_controller(held.raw(), self.function)?;
        controller.fail_controller(reason)
    }

    pub(crate) fn close(mut self, pages: &mut [DmaSegment]) -> Result<(), BringUpError> {
        if pages.len() != READ_BATCH
            || pages
                .iter()
                .zip(self.addresses)
                .any(|(page, address)| physical_address(page) != Some(address))
        {
            return Err(BringUpError::Isolation);
        }
        let mut held = STORAGE.lock();
        let controller = held
            .raw()
            .filter(|controller| controller.function == self.function)
            .ok_or(BringUpError::Isolation)?;
        if !self.flight.is_idle() && !controller.dma.is_settled() {
            let _ = controller.fail_controller::<()>(BringUpError::NotReady);
        }
        if controller.dma.must_retain() {
            self.queue.retain();
            for page in pages {
                page.retain();
            }
            return Err(BringUpError::NotReady);
        }
        let mut installed = crate::iommu::installed();
        let mut isolation = installed
            .space(self.function)
            .ok_or(BringUpError::Isolation)?;
        let unmapped = isolation.unmap_segments(pages).is_ok();
        let active = !controller.dma.is_quiesced();
        if !active && !self.queue.unmap_from(&mut isolation) || !unmapped {
            return Err(BringUpError::Isolation);
        }
        let index = usize::from(self.queue.id - IO_QUEUE - 1);
        controller.available_lanes[index] = Some(self.queue);
        controller.leased_lanes &= !(1 << index);
        Ok(())
    }
}

fn active_controller(
    controller: Option<&mut Controller>,
    function: pci_config::Address,
) -> Result<&mut Controller, BringUpError> {
    controller
        .filter(|controller| controller.function == function && !controller.dma.is_settled())
        .ok_or(BringUpError::NotReady)
}

fn physical_address(page: &DmaSegment) -> Option<u64> {
    page.address().map(PhysicalAddress::get)
}

fn outside_grant() -> BringUpError {
    BringUpError::InvalidTransfer(TransferError::OutsideNamespace)
}
