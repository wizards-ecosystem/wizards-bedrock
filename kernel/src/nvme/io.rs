use core::ops::Range;
use core::sync::atomic::{Ordering, fence};

use fat32::SECTOR_BYTES;
use nvme::{
    BlockTransfer, CONTROLLER_IDENTIFY_BYTES, Capabilities, Capacity, Command, Completion,
    NAMESPACE_IDENTIFY_BYTES, Namespace, PollLimit, TransferError,
};
use wost::mm::DmaSegment;
use x86_paging::PAGE_SIZE;

use super::{
    BringUpError, COMMAND_TIMEOUT_MS, Controller, ControllerRetirement, IO_QUEUE, LANES, NAMESPACE,
    POLL_ATTEMPTS, QueuePair, clock_ns, quarantine_controller, stop_controller, write,
    write_submission,
};
use crate::thread::ThreadContext;
use crate::{mem, warn};

#[derive(Debug)]
pub(super) struct TransferBuffer {
    segment: DmaSegment,
    cached_sectors: Option<Range<u64>>,
}

impl TransferBuffer {
    pub(super) const fn new(segment: DmaSegment) -> Self {
        Self {
            segment,
            cached_sectors: None,
        }
    }

    pub(super) const fn segment(&self) -> &DmaSegment {
        &self.segment
    }

    pub(super) fn segment_mut(&mut self) -> &mut DmaSegment {
        self.invalidate();
        &mut self.segment
    }

    pub(super) fn invalidate(&mut self) {
        self.cached_sectors = None;
    }

    fn cached_span(&self, first: u64) -> Option<(u64, u64)> {
        let sectors = self.cached_sectors.as_ref()?;
        sectors
            .contains(&first)
            .then(|| (first - sectors.start, sectors.end - first))
    }
}

impl Controller {
    pub(crate) const fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    pub(crate) const fn queue_entries(&self) -> u32 {
        self.admin.capacity.entries()
    }

    pub(super) fn identify(&mut self, capacity: Capacity) -> Result<(), BringUpError> {
        self.data.invalidate();
        let address = self
            .data
            .segment()
            .address()
            .ok_or(BringUpError::NoMemory)?
            .get();
        let command = Command::identify_controller(self.take_id(), address, PAGE_SIZE)
            .ok_or(BringUpError::NotReady)?;
        self.submit_admin(command)?;
        let mut identify = [0u8; CONTROLLER_IDENTIFY_BYTES];
        if !self.data.segment().read_at(0, &mut identify) {
            return Err(BringUpError::NoMemory);
        }
        self.store_serial = nvme::is_store_controller(&identify);
        let data_bytes = self.data.segment().len().ok_or(BringUpError::NoMemory)?;
        self.transfer_bytes = self.capabilities.transfer_limit(&identify).min(data_bytes);
        self.identify_namespace(address, capacity, bedrock_sha256::digest(&identify))
    }

    fn identify_namespace(
        &mut self,
        address: u64,
        capacity: Capacity,
        model: [u8; 32],
    ) -> Result<(), BringUpError> {
        let command = Command::identify_namespace(self.take_id(), NAMESPACE, address, PAGE_SIZE)
            .ok_or(BringUpError::NotReady)?;
        self.submit_admin(command)?;

        let mut identify = [0u8; NAMESPACE_IDENTIFY_BYTES];
        if !self.data.segment().read_at(0, &mut identify) {
            return Err(BringUpError::NoMemory);
        }
        let identity = [model, bedrock_sha256::digest(&identify)];
        if self.identity.is_some_and(|expected| expected != identity) {
            return Err(BringUpError::IdentityChanged);
        }
        self.configure_namespace(&identify, capacity)?;
        self.identity = Some(identity);
        Ok(())
    }

    fn configure_namespace(
        &mut self,
        identify: &[u8; NAMESPACE_IDENTIFY_BYTES],
        capacity: Capacity,
    ) -> Result<(), BringUpError> {
        let namespace = Namespace::parse(identify).map_err(BringUpError::InvalidNamespace)?;
        self.create_io_queues(capacity)?;
        self.blocks = namespace.blocks();
        self.block_bytes = namespace.block_bytes();
        Ok(())
    }

    fn create_io_queues(&mut self, capacity: Capacity) -> Result<(), BringUpError> {
        let max_depth = self.capabilities.max_queue_entries().min(64);
        let lanes = max_depth > nvme::READ_BATCH as u32;
        let wanted = if lanes { 1 + LANES as u16 } else { 1 };
        let negotiation = Command::number_of_queues(self.take_id(), wanted, wanted)
            .ok_or(BringUpError::QueueSize)?;
        let granted = self.submit_admin(negotiation)?.allocated_queue_pairs();
        self.lane_capacity = if lanes && granted >= u32::from(wanted) {
            Capacity::new(max_depth)
        } else {
            None
        };

        if self.identity.is_none() {
            // Owned before the first fallible domain transition, so retirement sees a partial map.
            self.io = Some(QueuePair::new(IO_QUEUE, capacity).ok_or(BringUpError::NoMemory)?);
        }
        // Reachable before the controller can be told about either queue.
        {
            let mut installed = crate::iommu::installed();
            let mut isolation = installed
                .space(self.function)
                .ok_or(BringUpError::Isolation)?;
            let pair = self.io.as_mut().ok_or(BringUpError::Isolation)?;
            if pair.capacity != capacity {
                return Err(BringUpError::QueueSize);
            }
            if !pair.map_into(&mut isolation) {
                return Err(BringUpError::Isolation);
            }
        }
        let (submission, completion) = self
            .io
            .as_ref()
            .ok_or(BringUpError::Isolation)?
            .addresses()?;
        self.program_io_pair(IO_QUEUE, capacity, submission, completion)
    }

    pub(super) fn program_io_pair(
        &mut self,
        queue: u16,
        capacity: Capacity,
        submission_address: u64,
        completion_address: u64,
    ) -> Result<(), BringUpError> {
        // The completion queue first since the submission queue names it; clear `IEN` polls it.
        let completion = Command::create_completion_queue(
            self.take_id(),
            queue,
            capacity,
            completion_address,
            PAGE_SIZE,
        )
        .ok_or(BringUpError::QueueSize)?;
        self.submit_admin(completion)?;

        let submission = Command::create_submission_queue(
            self.take_id(),
            queue,
            queue,
            capacity,
            submission_address,
            PAGE_SIZE,
        )
        .ok_or(BringUpError::QueueSize)?;
        self.submit_admin(submission)?;

        Ok(())
    }

    pub(crate) fn read_blocks(&mut self, lba: u64, blocks: u32) -> Result<(), BringUpError> {
        if !self.data.segment().has_mapping() {
            return Err(BringUpError::NotReady);
        }
        let request = self.validate_read(lba, blocks)?;
        self.submit_read(request)
    }

    pub(super) fn sector_count(&self) -> Option<u64> {
        self.blocks.checked_mul(self.sectors_per_block())
    }

    fn sectors_per_block(&self) -> u64 {
        u64::from(self.block_bytes) / SECTOR_BYTES as u64
    }

    pub(super) fn read_sectors(&mut self, first: u64, into: &mut [u8]) -> Result<(), BringUpError> {
        self.read_ahead(first, into, 0)
    }

    pub(super) fn read_ahead(
        &mut self,
        first: u64,
        mut into: &mut [u8],
        following_sectors: u64,
    ) -> Result<(), BringUpError> {
        if self.dma.is_settled() || !self.data.segment().has_mapping() {
            return Err(BringUpError::NotReady);
        }
        if !into.len().is_multiple_of(SECTOR_BYTES) {
            return Err(BringUpError::InvalidTransfer(TransferError::BlockSize));
        }
        let sectors = (into.len() / SECTOR_BYTES) as u64;
        if !first
            .checked_add(sectors)
            .and_then(|end| end.checked_add(following_sectors))
            .zip(self.sector_count())
            .is_some_and(|(end, capacity)| end <= capacity)
        {
            return Err(BringUpError::InvalidTransfer(
                TransferError::OutsideNamespace,
            ));
        }
        let sectors_per_block = self.sectors_per_block();
        let max_sectors = self.transfer_bytes / SECTOR_BYTES as u64;
        let mut sector = first;
        while !into.is_empty() {
            let want = (into.len() / SECTOR_BYTES) as u64;
            let (skip, available) = match self.data.cached_span(sector) {
                Some(hit) => hit,
                None => {
                    let skip = sector % sectors_per_block;
                    let copied = (want + following_sectors).min(max_sectors - skip);
                    let blocks = (skip + copied).div_ceil(sectors_per_block);
                    self.read_blocks(sector / sectors_per_block, blocks as u32)?;
                    let start = sector - skip;
                    let end = start + blocks * sectors_per_block;
                    self.data.cached_sectors = Some(start..end);
                    (skip, copied)
                }
            };
            let copied = want.min(available);
            let (chunk, rest) = into.split_at_mut(copied as usize * SECTOR_BYTES);
            if !self
                .data
                .segment()
                .read_at(skip as usize * SECTOR_BYTES, chunk)
            {
                return Err(BringUpError::NoMemory);
            }
            sector += copied;
            into = rest;
        }
        Ok(())
    }

    fn validate_read(&self, lba: u64, blocks: u32) -> Result<BlockTransfer, BringUpError> {
        let buffer_bytes = self.data.segment().len().ok_or(BringUpError::NotReady)?;
        BlockTransfer::new(
            lba,
            blocks,
            self.blocks,
            u64::from(self.block_bytes),
            buffer_bytes,
        )
        .and_then(|request| request.within_limit(self.transfer_bytes))
        .map_err(BringUpError::InvalidTransfer)
    }

    fn submit_read(&mut self, request: BlockTransfer) -> Result<(), BringUpError> {
        self.data.invalidate();
        let address = self
            .data
            .segment()
            .address()
            .ok_or(BringUpError::NotReady)?
            .get();
        let list = self.prp_list.address().map(wost::mm::PhysicalAddress::get);
        let command = Command::read(self.take_id(), NAMESPACE, address, PAGE_SIZE, request, list)
            .ok_or(BringUpError::NotReady)?;

        self.submit_on(IO_QUEUE, command, request.bytes() / SECTOR_BYTES as u64)
            .map(|_| ())
    }

    pub(super) fn take_id(&mut self) -> u16 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn submit_admin(&mut self, command: Command) -> Result<Completion, BringUpError> {
        self.submit_on(0, command, 0)
    }

    pub(super) fn submit_on(
        &mut self,
        queue_id: u16,
        command: Command,
        read_sectors: u64,
    ) -> Result<Completion, BringUpError> {
        let expected = command.id();
        let capabilities = self.capabilities;
        let submission_doorbell =
            nvme::doorbell(capabilities, queue_id, nvme::Doorbell::Submission)
                .ok_or(BringUpError::NotReady)?;

        {
            let queue = self.queue_mut(queue_id).ok_or(BringUpError::NotReady)?;
            if queue.capacity.has_room(queue.submission_head, queue.tail) != Some(true) {
                return Err(BringUpError::NotReady);
            }
        }
        if self.registers.is_none() {
            return Err(BringUpError::NotMapped);
        }
        if !self.dma.reserve() {
            return Err(BringUpError::NotReady);
        }

        // Reserve first: a refused staging cancels it; only a rung doorbell needs quiescence.
        let submission_tail = match self.stage_submission(queue_id, &command) {
            Ok(tail) => tail,
            Err(reason) => {
                assert!(
                    self.dma.cancel_unpublished(),
                    "an unpublished DMA reservation must be cancellable"
                );
                return Err(reason);
            }
        };
        let registers = &mut self.registers;
        fence(Ordering::Release);
        let Some(rung) = self.dma.publish_with(|publication| {
            registers
                .as_mut()
                .ok_or(BringUpError::NotMapped)
                .and_then(|registers| {
                    write_submission(publication, registers, submission_doorbell, submission_tail)
                })
        }) else {
            panic!("a prepared DMA reservation must publish exactly once");
        };
        if let Err(error) = rung {
            return self.fail_controller(error);
        }
        if read_sectors != 0 {
            crate::thread::account_read(read_sectors);
            #[cfg(feature = "selftest")]
            {
                self.read_commands += 1;
            }
        }
        let mut limit = PollLimit::after_ms(clock_ns(), COMMAND_TIMEOUT_MS, POLL_ATTEMPTS);
        #[cfg(feature = "selftest")]
        if self.force_timeout {
            limit = PollLimit::Attempts(0);
        }
        while limit.permit(clock_ns()) {
            let found = match self.poll_completion(queue_id) {
                Ok(found) => found,
                Err(reason) => {
                    return self.fail_controller(reason);
                }
            };

            if let Some(entry) = found {
                if let Err(reason) = self.accept_completion(queue_id, expected, &entry) {
                    return self.fail_controller(reason);
                }
                assert!(
                    self.dma.complete(),
                    "a matching completion must finish one published command"
                );
                if let Err(error) = self.acknowledge_completion(queue_id) {
                    return self.fail_controller(error);
                }
                if !entry.is_success() {
                    return Err(BringUpError::Command(entry.status));
                }
                return Ok(entry);
            }
            core::hint::spin_loop();
        }
        self.fail_controller(BringUpError::Timeout)
    }

    fn stage_submission(&mut self, queue_id: u16, command: &Command) -> Result<u32, BringUpError> {
        let queue = self.queue_mut(queue_id).ok_or(BringUpError::NotReady)?;
        queue.stage(queue.tail, command)?;
        queue.tail = queue
            .capacity
            .next(queue.tail)
            .ok_or(BringUpError::NotReady)?;
        Ok(queue.tail)
    }

    fn poll_completion(&mut self, queue_id: u16) -> Result<Option<Completion>, BringUpError> {
        self.queue_mut(queue_id)
            .ok_or(BringUpError::NotReady)?
            .poll()
    }

    fn accept_completion(
        &mut self,
        queue_id: u16,
        expected: u16,
        entry: &Completion,
    ) -> Result<(), BringUpError> {
        let provenance = self.queue_mut(queue_id).is_some_and(|queue| {
            entry.phase == queue.phase
                && entry.matches_submission(queue_id, expected, queue.tail, queue.capacity)
        });
        if !provenance {
            return Err(BringUpError::UnexpectedCompletion {
                queue: entry.submission_queue,
                id: entry.id,
                submission_head: entry.submission_head,
            });
        }
        let queue = self.queue_mut(queue_id).ok_or(BringUpError::NotReady)?;
        queue.submission_head = u32::from(entry.submission_head);
        queue.advance_completion()
    }

    fn acknowledge_completion(&mut self, queue_id: u16) -> Result<(), BringUpError> {
        let doorbell = nvme::doorbell(self.capabilities, queue_id, nvme::Doorbell::Completion)
            .ok_or(BringUpError::NotReady)?;
        let head = self
            .queue_mut(queue_id)
            .map(|queue| queue.completion_head)
            .ok_or(BringUpError::NotReady)?;
        self.registers
            .as_mut()
            .ok_or(BringUpError::NotMapped)
            .and_then(|registers| write(registers, doorbell, head))
    }

    pub(super) fn fail_controller<T>(&mut self, error: BringUpError) -> Result<T, BringUpError> {
        warn!("nvme: {error}, stopping the controller");
        let restartable = error == BringUpError::Timeout
            && !self.dma.is_settled()
            && self.device.is_some()
            && !self.store_serial
            && self.write_data.is_none();
        self.stop_dma();
        if self.dma.is_quiesced() {
            if self.revoke_dma() {
                self.restartable = restartable;
            } else {
                warn!("nvme: a quiesced controller still has a dma mapping");
            }
        }
        Err(error)
    }

    pub(super) fn stop_dma(&mut self) {
        self.data.invalidate();
        if !self.dma.is_settled() {
            if self.leased_lanes != 0 {
                super::lane::QUIESCING.store(true, Ordering::Release);
            }
            match stop_controller(self) {
                Ok(stopped) => stopped.quiesce(),
                Err(_) => self.dma.retain_unquiesced(),
            }
        }

        if self.dma.must_retain() {
            self.admin.retain();
            if let Some(queue) = self.io.as_mut() {
                queue.retain();
            }
            for queue in self.available_lanes.iter_mut().flatten() {
                queue.retain_mapped();
            }
            self.data.segment_mut().retain();
            if let Some(data) = self.write_data.as_mut() {
                data.retain();
            }
            self.prp_list.retain();
        }
    }

    pub(super) fn has_dma_mappings(&self) -> bool {
        self.admin.has_mappings()
            || self.io.as_ref().is_some_and(QueuePair::has_mappings)
            || self
                .available_lanes
                .iter()
                .flatten()
                .any(QueuePair::has_mappings)
            || self.data.segment().has_mapping()
            || self
                .write_data
                .as_ref()
                .is_some_and(DmaSegment::has_mapping)
            || self.prp_list.has_mapping()
    }

    pub(super) fn revoke_dma(&mut self) -> bool {
        assert!(
            self.dma.is_quiesced(),
            "the controller must stop before revoking its DMA mappings"
        );
        if !self.has_dma_mappings() {
            return true;
        }
        let mut installed = crate::iommu::installed();
        let Some(mut isolation) = installed.space(self.function) else {
            return false;
        };
        let admin = self.admin.unmap_from(&mut isolation);
        let io = self
            .io
            .as_mut()
            .is_none_or(|queue| queue.unmap_from(&mut isolation));
        let mut lanes = true;
        for queue in self.available_lanes.iter_mut().flatten() {
            lanes &= queue.unmap_from(&mut isolation);
        }
        let data = !self.data.segment().has_mapping()
            || isolation.unmap_segment(self.data.segment_mut()).is_ok();
        let write_data = self
            .write_data
            .as_mut()
            .is_none_or(|data| !data.has_mapping() || isolation.unmap_segment(data).is_ok());
        let list =
            !self.prp_list.has_mapping() || isolation.unmap_segment(&mut self.prp_list).is_ok();
        admin && io && lanes && data && write_data && list
    }

    pub(crate) fn retire(
        mut self,
        device: &mut crate::pci::Device,
        context: &mut ThreadContext,
    ) -> ControllerRetirement {
        if let Err(reason) = device.disable_bus_master_for_retirement() {
            warn!("nvme: bus-master retirement fence refused: {reason}");
            self.stop_dma();
            return quarantine_controller(self);
        }
        self.stop_dma();
        if !self.dma.is_quiesced() {
            return quarantine_controller(self);
        }
        if !self.revoke_dma() {
            warn!("nvme: a dma mapping stayed reachable during retirement");
            return quarantine_controller(self);
        }
        let Some(registers) = self.registers.take() else {
            return quarantine_controller(self);
        };
        match mem::unmap_mapped_pci_bar_exact(context, registers) {
            mem::MappedPciBarRetirement::Retired => ControllerRetirement::Retired,
            mem::MappedPciBarRetirement::Retained(registers) => {
                self.registers = Some(registers);
                quarantine_controller(self)
            }
            mem::MappedPciBarRetirement::Quarantined => quarantine_controller(self),
        }
    }

    #[cfg(feature = "selftest")]
    pub(super) fn a_timeout_quiesces_before_dma_returns(&mut self) -> bool {
        let mut sector = [0; SECTOR_BYTES];
        if self.read_sectors(0, &mut sector).is_err() {
            return false;
        }
        self.force_timeout = true;
        let result = self.read_blocks(0, 1);
        self.force_timeout = false;

        matches!(result, Err(BringUpError::Timeout))
            && self.dma.is_quiesced()
            && !self.has_dma_mappings()
            && !self.data.segment().is_retained()
            && self.data.cached_sectors.is_none()
            && matches!(
                self.read_sectors(0, &mut sector),
                Err(BringUpError::NotReady)
            )
    }

    #[cfg(feature = "selftest")]
    pub(super) fn read_unmapped_for_test(&mut self) -> Result<(), BringUpError> {
        assert!(
            !self.data.segment().has_mapping(),
            "the isolation witness requires a revoked transfer page"
        );
        let request = self.validate_read(0, 1)?;
        self.submit_read(request)
    }

    fn queue_mut(&mut self, queue_id: u16) -> Option<&mut QueuePair> {
        if queue_id == self.admin.id {
            return Some(&mut self.admin);
        }
        self.io.as_mut().filter(|queue| queue.id == queue_id)
    }
}
