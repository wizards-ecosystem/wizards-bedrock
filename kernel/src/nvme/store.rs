use fat32::SECTOR_BYTES;
use image_authority::{Lookup, Read, Resolution};
use image_store::{BLOCK_BYTES, Block, Digest, Error, Medium, Owner, ReadOnly, Store};
use native_abi::limits::READ_BYTES;
use nvme::{
    Command, PollLimit, StorePartition, StoreStep, WORLD_STORE_OWNER, configuration, register,
    status,
};
use wost::arch::current::pci::MappedBar;
use wost::mm::{self, DmaSegment};
use x86_paging::PAGE_SIZE;

use super::{
    BringUpError, COMMAND_TIMEOUT_MS, Controller, IO_QUEUE, NAMESPACE, STORAGE, clock_ns,
    fallback_polls, read, write,
};
use crate::{storage::StoreProvision, warn};

#[derive(Debug)]
pub(super) struct StoreMedium<'controller> {
    controller: &'controller mut Controller,
    partition: StorePartition,
    read_ahead: bool,
}

#[derive(Debug)]
pub(super) enum Mount {
    Images {
        partition: StorePartition,
        root: ReadOnly,
    },
    Worlds(StorePartition),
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
        if controller.write_data.is_some() || controller.leased_lanes != 0 {
            return Err(StoreAdmissionError::Device(BringUpError::NotReady));
        }
        let mut mbr = [0; SECTOR_BYTES];
        controller
            .read_sectors(0, &mut mbr)
            .map_err(StoreAdmissionError::Device)?;
        let partition = StorePartition::parse(&mbr, controller.blocks, controller.block_bytes)
            .ok_or(StoreAdmissionError::Unprovisioned)?;
        if matches!(
            provision.step(),
            StoreStep::Publish | StoreStep::Reassign | StoreStep::Worlds
        ) && let Err(reason) = controller.map_store_writer()
        {
            return controller
                .fail_controller(reason)
                .map_err(StoreAdmissionError::Device);
        }
        Ok(Self {
            controller,
            partition,
            read_ahead: false,
        })
    }

    pub(super) fn block_bytes(&self) -> u32 {
        self.controller.block_bytes
    }

    pub(super) fn serve(mut self, owner: Owner) -> Result<(Mount, StoreGrant), Error> {
        if self.controller.write_data.is_some() {
            return Err(Error::Io);
        }
        let root = ReadOnly::open(&mut self, owner)?;
        let mount = Mount::Images {
            partition: self.partition,
            root,
        };
        Ok((mount, StoreGrant { _private: () }))
    }

    pub(super) fn claim_worlds(&mut self) -> Result<Mount, Error> {
        if self.controller.write_data.is_none() {
            return Err(Error::Io);
        }
        Store::claim(self, WORLD_STORE_OWNER)?;
        Ok(Mount::Worlds(self.partition))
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
    let mut storage = STORAGE.lock();
    let super::Storage {
        controller,
        mounted,
    } = &mut *storage;
    let Some(Mount::Images { partition, root }) = mounted.as_ref() else {
        return Err(Error::Unclaimed);
    };
    let mut medium = StoreMedium {
        controller: controller.as_mut().ok_or(Error::Unclaimed)?,
        partition: *partition,
        read_ahead: false,
    };
    operation(root, &mut medium)
}

impl super::Storage {
    fn world_medium(&mut self) -> Result<StoreMedium<'_>, Error> {
        let Some(Mount::Worlds(partition)) = self.mounted.as_ref() else {
            return Err(Error::Unclaimed);
        };
        let controller = self.controller.as_mut().ok_or(Error::Io)?;
        if controller.dma.is_settled()
            || !controller.data.segment().has_mapping()
            || !controller
                .write_data
                .as_ref()
                .is_some_and(DmaSegment::has_mapping)
        {
            return Err(Error::Io);
        }
        Ok(StoreMedium {
            controller,
            partition: *partition,
            read_ahead: false,
        })
    }
}

pub(crate) fn admit_world_store() -> Result<(), Error> {
    STORAGE.lock().world_medium().map(drop)
}

fn with_world_store(
    operation: impl FnOnce(&mut StoreMedium<'_>) -> Result<(), Error>,
) -> Result<(), Error> {
    let mut storage = STORAGE.lock();
    let mut medium = storage.world_medium()?;
    operation(&mut medium)
}

pub(crate) fn save_world(
    bytes: u64,
    digest: Digest,
    source: impl FnMut(u64, &mut [u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    with_world_store(|medium| {
        Store::open(medium, WORLD_STORE_OWNER)?.publish_from(bytes, digest, source)?;
        Ok(())
    })
}

pub(crate) fn load_world(
    digest: Digest,
    bytes: u64,
    sink: impl FnMut(u64, &[u8]) -> Result<(), Error>,
) -> Result<(), Error> {
    with_world_store(|medium| {
        medium.controller.data.invalidate();
        medium.read_ahead = true;
        Store::open(medium, WORLD_STORE_OWNER)?.read_into_with(
            digest,
            bytes,
            sink,
            wost::arch::current::sha256::accelerator(),
        )
    })
}

pub(crate) fn lookup_image<Slot>(request: Lookup<Slot>) -> Resolution<Slot, Error> {
    let result = with_store(|root, medium| root.len(medium, request.digest()));
    request.resolve(result)
}

pub(crate) fn read_image(
    request: Read<READ_BYTES>,
    scratch: &mut [u8; READ_BYTES],
) -> Result<(usize, &[u8]), Error> {
    let (digest, offset, into) = request.source(scratch);
    let count = with_store(|root, medium| root.read(medium, digest, offset, into))?;
    request.complete(scratch, count).ok_or(Error::Bounds)
}

impl Medium for StoreMedium<'_> {
    fn blocks(&self) -> u64 {
        self.partition.blocks(BLOCK_BYTES)
    }

    fn read(&mut self, block: u64, into: &mut Block) -> Result<(), Error> {
        self.read_ahead(block, 0, into)
    }

    fn read_ahead(&mut self, block: u64, following: u64, into: &mut Block) -> Result<(), Error> {
        let transfer = self
            .partition
            .transfer(block, BLOCK_BYTES)
            .map_err(|_| Error::Bounds)?;
        let sector =
            transfer.lba() * (u64::from(self.controller.block_bytes) / SECTOR_BYTES as u64);
        let following = if self.read_ahead {
            following.min(self.blocks() - block - 1) * (BLOCK_BYTES / SECTOR_BYTES) as u64
        } else {
            0
        };
        self.controller
            .read_ahead(sector, into, following)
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
        if self.write_data.is_some() || self.dma.is_settled() {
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
