use core::sync::atomic::Ordering;

use super::{BringUpError, Controller, DmaState, disable, lane, preparation};
use crate::{info, pci, warn};

pub(crate) fn readmit_for_grant(blocks: &core::ops::Range<u64>) -> Result<(), BringUpError> {
    let mut held = super::STORAGE.lock();
    let controller = held.raw().ok_or(BringUpError::NotReady)?;
    if !controller.dma.is_settled() {
        return Ok(());
    }
    if blocks.end > controller.blocks
        || blocks.end.saturating_sub(blocks.start) < nvme::READ_BATCH as u64
    {
        return Err(BringUpError::NotReady);
    }
    controller.restart()
}

impl Controller {
    // Only a fresh grant can retry. Neither file reads nor old driver calls replay commands.
    fn restart(&mut self) -> Result<(), BringUpError> {
        if !self.restartable
            || !self.dma.is_quiesced()
            || self.leased_lanes != 0
            || self.has_dma_mappings()
            || self.identity.is_none()
        {
            return Err(BringUpError::NotReady);
        }
        self.restartable = false;
        let mut device = self.device.take().ok_or(BringUpError::NotReady)?;
        let result = self.rebuild(&mut device);
        if let Err(reason) = result {
            self.stop_dma();
            if self.dma.is_quiesced() && !self.revoke_dma() {
                warn!("nvme: failed readmission retained DMA mappings");
            }
            if device.disable_bus_master_for_retirement().is_err() {
                warn!("nvme: the requester could not be fenced after readmission failed");
            }
            warn!("nvme: controller readmission failed: {reason}");
        } else {
            lane::QUIESCING.store(false, Ordering::Release);
            info!("nvme: read-only controller readmitted after timeout");
        }
        self.device = Some(device);
        result
    }

    fn rebuild(&mut self, device: &mut pci::Device) -> Result<(), BringUpError> {
        device
            .disable_bus_master_for_retirement()
            .and_then(|()| device.verify_bus_master_fence())
            .map_err(|_| BringUpError::Isolation)?;
        let registers = self.registers.as_mut().ok_or(BringUpError::NotMapped)?;
        if preparation::read_capabilities(registers)? != self.capabilities {
            return Err(BringUpError::IdentityChanged);
        }
        disable(registers, self.capabilities)?;
        let capacity = self.admin.capacity;
        self.admin.reset()?;
        self.io.as_mut().ok_or(BringUpError::NotReady)?.reset()?;
        for lane in &mut self.available_lanes {
            lane.as_mut().ok_or(BringUpError::NotReady)?.reset()?;
        }
        self.lane_capacity = None;
        self.next_id = 1;
        preparation::program_admin_registers(registers, &self.admin, capacity)?;
        self.dma = DmaState::idle();
        self.admit(device).map_err(|_| BringUpError::Isolation)?;
        self.activate(preparation::controller_configuration(), capacity)?;
        self.read_blocks(0, 1)?;
        device.verify_command().map_err(|_| BringUpError::Isolation)
    }
}
