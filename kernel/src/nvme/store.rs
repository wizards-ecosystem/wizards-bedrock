use fat32::SECTOR_BYTES;
use image_store::{BLOCK_BYTES, Block, Digest, Error, Medium, Owner, ReadOnly};
use nvme::{Command, PollLimit, StorePartition, StoreStep, configuration, register, status};
use wost::arch::current::pci::MappedBar;
use wost::mm::{self, DmaSegment};
use x86_paging::PAGE_SIZE;

use super::{
    BringUpError, COMMAND_TIMEOUT_MS, CONTROLLER, Controller, IO_QUEUE, NAMESPACE, clock_ns,
    fallback_polls, read, write,
};
use crate::{storage::StoreProvision, warn};

#[derive(Debug)]
pub(super) struct StoreMedium<'controller> {
    controller: &'controller mut Controller,
    partition: StorePartition,
}

#[derive(Debug)]
pub(super) struct ReadOnlyStore {
    partition: StorePartition,
    root: ReadOnly,
}

#[derive(Debug)]
pub(crate) struct StoreGrant {
    _private: (),
}

#[derive(Debug)]
pub(crate) enum StoreAdmissionError {
    WrongController,
    Unprovisioned,
    Device(BringUpError),
}

impl core::fmt::Display for StoreAdmissionError {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::WrongController => {
                formatter.write_str("the controller identity does not match the scratch handoff")
            }
            Self::Unprovisioned => formatter
                .write_str("the scratch partition table does not match the provisioned geometry"),
            Self::Device(reason) => reason.fmt(formatter),
        }
    }
}

impl<'controller> StoreMedium<'controller> {
    pub(super) fn open(
        controller: &'controller mut Controller,
        provision: StoreProvision,
    ) -> Result<Self, StoreAdmissionError> {
        if controller.function != provision.address() || !controller.store_serial {
            return Err(StoreAdmissionError::WrongController);
        }
        if controller.read_only_store.is_some()
            || controller.write_data.is_some()
            || controller.leased_lanes != 0
        {
            return Err(StoreAdmissionError::Device(BringUpError::NotReady));
        }
        let mut mbr = [0; SECTOR_BYTES];
        controller
            .read_sectors(0, &mut mbr)
            .map_err(StoreAdmissionError::Device)?;
        let partition = StorePartition::parse(&mbr, controller.blocks, controller.block_bytes)
            .ok_or(StoreAdmissionError::Unprovisioned)?;
        if matches!(provision.step(), StoreStep::Publish | StoreStep::Reassign)
            && let Err(reason) = controller.map_store_writer()
        {
            return controller
                .fail_controller(reason)
                .map_err(StoreAdmissionError::Device);
        }
        Ok(Self {
            controller,
            partition,
        })
    }

    pub(super) fn block_bytes(&self) -> u32 {
        self.controller.block_bytes
    }

    pub(super) fn serve(mut self, owner: Owner) -> Result<StoreGrant, Error> {
        if self.controller.leased_lanes != 0
            || self.controller.write_data.is_some()
            || self.controller.read_only_store.is_some()
        {
            return Err(Error::Io);
        }
        let root = ReadOnly::open(&mut self, owner)?;
        self.controller.read_only_store = Some(ReadOnlyStore {
            partition: self.partition,
            root,
        });
        Ok(StoreGrant { _private: () })
    }

    pub(super) fn shutdown(self) -> Result<(), BringUpError> {
        let controller = self.controller;
        let result = if controller.write_data.is_some() {
            controller.flush_store()
        } else {
            Ok(())
        }
        .and_then(|()| controller.notify_normal_shutdown());
        if let Err(reason) = result {
            return controller.fail_controller(reason);
        }
        controller.stop_dma();
        if !controller.dma.is_quiesced() {
            return Err(BringUpError::NotReady);
        }
        if !controller.revoke_dma() {
            return Err(BringUpError::Isolation);
        }
        Ok(())
    }
}

fn with_store<T>(
    operation: impl FnOnce(&ReadOnly, &mut StoreMedium<'_>) -> Result<T, Error>,
) -> Result<T, Error> {
    let mut held = CONTROLLER.lock();
    let controller = held.as_mut().ok_or(Error::Unclaimed)?;
    let ReadOnlyStore { partition, root } =
        controller.read_only_store.take().ok_or(Error::Unclaimed)?;
    let mut medium = StoreMedium {
        controller,
        partition,
    };
    let result = operation(&root, &mut medium);
    medium.controller.read_only_store = Some(ReadOnlyStore {
        partition: medium.partition,
        root,
    });
    result
}

pub(crate) fn image_len(digest: Digest) -> Result<u64, Error> {
    with_store(|root, medium| root.len(medium, digest))
}

pub(crate) fn read_image(digest: Digest, offset: u64, into: &mut [u8]) -> Result<usize, Error> {
    with_store(|root, medium| root.read(medium, digest, offset, into))
}

impl Medium for StoreMedium<'_> {
    fn blocks(&self) -> u64 {
        self.partition.blocks(BLOCK_BYTES)
    }

    fn read(&mut self, block: u64, into: &mut Block) -> Result<(), Error> {
        let transfer = self
            .partition
            .transfer(block, BLOCK_BYTES)
            .map_err(|_| Error::Bounds)?;
        let sector =
            transfer.lba() * (u64::from(self.controller.block_bytes) / SECTOR_BYTES as u64);
        self.controller
            .read_sectors(sector, into)
            .map_err(report_io)
    }

    fn write(&mut self, block: u64, bytes: &Block) -> Result<(), Error> {
        let transfer = self
            .partition
            .transfer(block, BLOCK_BYTES)
            .map_err(|_| Error::Bounds)?;
        let request = transfer
            .within_limit(self.controller.transfer_bytes)
            .map_err(|reason| report_io(BringUpError::InvalidTransfer(reason)))?;
        let controller = &mut self.controller;
        if controller.dma.is_settled() {
            return Err(Error::Io);
        }
        let data = controller
            .write_data
            .as_mut()
            .filter(|buffer| buffer.has_mapping())
            .ok_or(Error::Io)?;
        let address = data.address().ok_or(Error::Io)?.get();
        if !data.write_at(0, bytes) {
            return Err(Error::Io);
        }
        controller.data.invalidate();
        let command = Command::write(
            controller.take_id(),
            NAMESPACE,
            address,
            PAGE_SIZE,
            request,
            None,
        )
        .ok_or(Error::Io)?;
        controller
            .submit_on(IO_QUEUE, command, 0)
            .map(|_| ())
            .map_err(report_io)
    }

    fn flush(&mut self) -> Result<(), Error> {
        self.controller.flush_store().map_err(report_io)
    }
}

impl Controller {
    fn map_store_writer(&mut self) -> Result<(), BringUpError> {
        if self.write_data.is_some() || self.read_only_store.is_some() || self.dma.is_settled() {
            return Err(BringUpError::NotReady);
        }
        let pages = (BLOCK_BYTES as u64).div_ceil(PAGE_SIZE) as usize;
        let data = mm::allocate_contiguous(pages, 1)
            .and_then(DmaSegment::zeroed)
            .ok_or(BringUpError::NoMemory)?;
        let data = self.write_data.insert(data);
        let mut installed = crate::iommu::installed();
        let mut isolation = installed
            .space(self.function)
            .ok_or(BringUpError::Isolation)?;
        isolation
            .map_segment_for_device_read(data)
            .map_err(|_| BringUpError::Isolation)
    }

    fn flush_store(&mut self) -> Result<(), BringUpError> {
        if self.dma.is_settled() {
            return Err(BringUpError::NotReady);
        }
        let command = Command::flush(self.take_id(), NAMESPACE).ok_or(BringUpError::NotReady)?;
        self.submit_on(IO_QUEUE, command, 0).map(|_| ())
    }

    fn notify_normal_shutdown(&mut self) -> Result<(), BringUpError> {
        if self.dma.is_settled() {
            return Err(BringUpError::NotReady);
        }
        let registers = self.registers.as_mut().ok_or(BringUpError::NotMapped)?;
        let cc = read(registers, register::CC)?;
        if cc & configuration::ENABLE == 0 || cc & configuration::SHUTDOWN_MASK != 0 {
            return Err(BringUpError::NotReady);
        }
        write(registers, register::CC, cc | configuration::SHUTDOWN_NORMAL)?;
        wait_for_shutdown(
            registers,
            self.capabilities.timeout_ms().max(COMMAND_TIMEOUT_MS),
        )
    }
}

fn wait_for_shutdown(registers: &MappedBar, timeout_ms: u64) -> Result<(), BringUpError> {
    let mut limit = PollLimit::after_ms(clock_ns(), timeout_ms, fallback_polls(timeout_ms));
    while limit.permit(clock_ns()) {
        let csts = read(registers, register::CSTS)?;
        if csts & (status::FATAL | status::SHUTDOWN_MASK) == status::SHUTDOWN_COMPLETE {
            return Ok(());
        }
        if csts & status::FATAL != 0 {
            return Err(BringUpError::NotReady);
        }
        core::hint::spin_loop();
    }
    Err(BringUpError::Timeout)
}

fn report_io(reason: BringUpError) -> Error {
    warn!("nvme-store: {reason}");
    Error::Io
}
