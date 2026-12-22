use core::sync::atomic::{Ordering, fence};

use e1000e::register as r;
use e1000e::{
    DESCRIPTOR_BYTES, DESCRIPTORS, PAGES, RX_BUFFERS, RX_RING_PAGE, TX_BUFFERS, TX_RING_PAGE,
};
use pci_config::{Address, Capabilities, Msix, MsixControl};
use timebase::PollLimit;
use wost::arch::current::{
    pci::{MappedBar, read},
    vtd::DmaAccess,
};
use wost::mm::DmaSegment;
use wost::mmio::MmioError;

use crate::arch::current::vector;
use crate::pci::{self, Function, MemoryBarAdmission};
use crate::thread::ThreadContext;
use crate::{iommu, mem, time, warn};

pub(super) struct Device {
    lease: pci::Device,
    registers: MappedBar,
    table: MappedBar,
    msix: Msix,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Error {
    Mmio(MmioError),
    Link,
    Reset,
    Interrupt,
    Memory,
    Isolation,
    Admission,
}

impl From<MmioError> for Error {
    fn from(error: MmioError) -> Self {
        Self::Mmio(error)
    }
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Mmio(error) => write!(f, "{error}"),
            Self::Link => f.write_str("link unavailable"),
            Self::Reset => f.write_str("reset did not complete"),
            Self::Interrupt => f.write_str("MSI-X routing refused"),
            Self::Memory => f.write_str("client memory unavailable"),
            Self::Isolation => f.write_str("DMA isolation refused"),
            Self::Admission => f.write_str("PCI bus mastering refused"),
        }
    }
}

impl Device {
    pub(super) fn claim(context: &mut ThreadContext, function: &Function) -> Option<Self> {
        let mut lease = pci::lease(function.at).ok()?;
        let Some(msix) = discover_msix(&lease, function) else {
            release(lease, true);
            return None;
        };
        let table_bar = usize::from(msix.table().bar());
        if table_bar == 0 || lease.verify_bus_master_fence().is_err() {
            release(lease, table_bar == 0);
            return None;
        }
        let registers = match pci::open_memory_bar(&mut lease, context, 0) {
            MemoryBarAdmission::Admitted(mapping) => mapping,
            other => {
                release(lease, matches!(other, MemoryBarAdmission::Refused));
                return None;
            }
        };
        let mut device = match pci::open_memory_bar(&mut lease, context, table_bar) {
            MemoryBarAdmission::Admitted(table) => Self {
                lease,
                registers,
                table,
                msix,
            },
            other => {
                let released = retire_bar(context, registers);
                release(
                    lease,
                    released && matches!(other, MemoryBarAdmission::Refused),
                );
                return None;
            }
        };
        if let Err(error) = device.reset() {
            warn!("e1000e: {} probe refused: {error}", device.at());
            device.quarantine();
            return None;
        }
        Some(device)
    }

    pub(super) const fn at(&self) -> Address {
        self.lease.at()
    }

    pub(super) fn start(
        &mut self,
        pages: &mut [DmaSegment],
        destination: u32,
    ) -> Result<(), Error> {
        if pages.len() != PAGES || !pages.iter_mut().all(DmaSegment::zero) {
            return Err(Error::Memory);
        }
        self.reset()?;
        if !matches!(
            iommu::establish(&self.lease),
            iommu::EstablishOutcome::Established
        ) {
            return Err(Error::Isolation);
        }
        let message = {
            let mut fabric = iommu::installed();
            let mut isolation = fabric.space(self.at()).ok_or(Error::Isolation)?;
            isolation
                .map_segments(pages, |page| match page {
                    0..TX_BUFFERS => DmaAccess::ReadWrite,
                    TX_BUFFERS..RX_BUFFERS => DmaAccess::Read,
                    _ => DmaAccess::Write,
                })
                .map_err(|_| Error::Isolation)?;
            let message = isolation
                .route_interrupts(vector::E1000E, &[destination])
                .map_err(|_| Error::Interrupt)?
                .next()
                .ok_or(Error::Interrupt)?;
            let domain = isolation.domain().ok_or(Error::Isolation)?;
            let interrupts = isolation.interrupt_isolation().ok_or(Error::Isolation)?;
            iommu::admit_upstream_bus_master(&domain, &interrupts).map_err(|_| Error::Admission)?;
            self.lease
                .admit_e1000e_bus_master(&self.registers, domain, interrupts)
                .map_err(|_| Error::Admission)?;
            message
        };

        self.program_interrupt(message.address, message.data)?;
        self.configure(pages)?;
        Ok(())
    }

    fn reset(&mut self) -> Result<(), Error> {
        self.lease
            .set_msix(self.msix, MsixControl::Disabled)
            .ok_or(Error::Interrupt)?;
        self.registers.write_u32(r::IMC, u32::MAX)?;
        self.registers.write_u32(r::RCTL, 0)?;
        self.registers.write_u32(r::TCTL, 0)?;
        let control = self.registers.read_u32(r::CTRL)?;
        self.registers.write_u32(r::CTRL, control | r::CTRL_RESET)?;
        let mut limit = PollLimit::after_ms(clock_ns(), 100, 100_000);
        while limit.permit(clock_ns()) {
            let control = self.registers.read_u32(r::CTRL)?;
            let eeprom = self.registers.read_u32(r::EECD)?;
            if control & r::CTRL_RESET == 0 && eeprom & r::EEPROM_AUTO_READ != 0 {
                self.registers.write_u32(r::IMC, u32::MAX)?;
                let _pending = self.registers.read_u32(r::ICR)?;
                if self.registers.read_u32(r::IMS)? == 0 {
                    return Ok(());
                }
                break;
            }
            core::hint::spin_loop();
        }
        Err(Error::Reset)
    }

    fn program_interrupt(&mut self, address: u32, data: u32) -> Result<(), Error> {
        self.lease
            .set_msix(self.msix, MsixControl::Masked)
            .ok_or(Error::Interrupt)?;
        let range = self.msix.table();
        let entry = |index: u16| {
            range
                .offset_for(u32::from(index) * Msix::ENTRY_BYTES, Msix::ENTRY_BYTES)
                .ok_or(Error::Interrupt)
        };
        for index in 0..self.msix.vectors() {
            let control = entry(index)? + 12;
            self.table.write_u32(control, 1)?;
            if self.table.read_u32(control)? & 1 != 1 {
                return Err(Error::Interrupt);
            }
        }
        let base = entry(0)?;
        self.table.write_u32(base, address)?;
        self.table.write_u32(base + 4, 0)?;
        self.table.write_u32(base + 8, data)?;
        if self.table.read_u32(base)? != address
            || self.table.read_u32(base + 4)? != 0
            || self.table.read_u32(base + 8)? != data
        {
            return Err(Error::Interrupt);
        }
        self.table.write_u32(base + 12, 0)?;
        if self.table.read_u32(base + 12)? & 1 != 0 {
            return Err(Error::Interrupt);
        }
        self.registers.write_u32(r::IVAR, r::IVAR_PAIR)?;
        self.registers.write_u32(r::EIAC, r::INTERRUPT_QUEUES)?;
        self.registers.write_u32(r::IAM, 0)?;
        let control =
            self.registers.read_u32(r::CTRL_EXT)? | r::CTRL_EXT_PBA_CLEAR | r::CTRL_EXT_IAME;
        self.registers.write_u32(r::CTRL_EXT, control)?;
        self.lease
            .set_msix(self.msix, MsixControl::Enabled)
            .ok_or(Error::Interrupt)?;
        Ok(())
    }

    fn configure(&mut self, pages: &[DmaSegment]) -> Result<(), Error> {
        self.program_ring(pages, TX_RING_PAGE, r::TDBAL, r::TDLEN, r::TDH, r::TDT)?;
        self.program_ring(pages, RX_RING_PAGE, r::RDBAL, r::RDLEN, r::RDH, r::RDT)?;
        self.registers
            .write_u32(r::TXDCTL, r::QUEUE_ENABLE | r::WRITEBACK_ONE)?;
        self.registers
            .write_u32(r::RXDCTL, r::QUEUE_ENABLE | r::WRITEBACK_ONE)?;
        self.registers.write_u32(r::TXDCTL1, 0)?;
        self.registers.write_u32(r::RXDCTL1, 0)?;
        self.registers.write_u32(r::RFCTL, 0)?;
        self.registers.write_u32(r::MRQC, 0)?;
        self.registers.write_u32(r::TIPG, r::TIPG_COPPER)?;
        self.registers.write_u32(r::RXCSUM, 0)?;
        self.registers.write_u32(r::RADV, 0)?;
        let control = self.registers.read_u32(r::CTRL)? | r::CTRL_SET_LINK_UP;
        self.registers.write_u32(r::CTRL, control)?;
        let transmit =
            r::ENABLE | r::TCTL_PAD | r::TCTL_COLLISION_THRESHOLD | r::TCTL_COLLISION_DISTANCE;
        let receive =
            r::ENABLE | r::RCTL_UNICAST_PROMISCUOUS | r::RCTL_BROADCAST | r::RCTL_STRIP_CRC;
        self.registers.write_u32(r::TCTL, transmit)?;
        self.registers.write_u32(r::RCTL, receive)?;
        let _pending = self.registers.read_u32(r::ICR)?;
        self.registers.write_u32(r::IMS, r::INTERRUPT_QUEUES)?;
        let mut limit = PollLimit::after_ms(clock_ns(), 1_000, 1_000_000);
        while limit.permit(clock_ns()) {
            if self.registers.read_u32(r::STATUS)? & r::STATUS_LINK_UP != 0 {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(Error::Link)
    }

    fn program_ring(
        &mut self,
        pages: &[DmaSegment],
        page: usize,
        base: usize,
        length: usize,
        head: usize,
        tail: usize,
    ) -> Result<(), Error> {
        let address = pages[page].address().ok_or(Error::Memory)?.get();
        self.registers.write_u32(base, address as u32)?;
        self.registers.write_u32(base + 4, (address >> 32) as u32)?;
        self.registers
            .write_u32(length, (DESCRIPTORS * DESCRIPTOR_BYTES) as u32)?;
        self.registers.write_u32(head, 0)?;
        self.registers.write_u32(tail, 0)?;
        Ok(())
    }

    pub(super) fn publish(
        &mut self,
        receive: Option<u32>,
        transmit: Option<u32>,
    ) -> Result<(), MmioError> {
        #[cfg(feature = "e1000e-timings")]
        let timed = receive.is_some() && transmit.is_some();
        #[cfg(feature = "e1000e-timings")]
        if timed {
            super::timings::publishing();
        }
        fence(Ordering::Release);
        if let Some(tail) = receive {
            self.registers.write_u32(r::RDT, tail)?;
        }
        if let Some(tail) = transmit {
            self.registers.write_u32(r::TDT, tail)?;
        }
        #[cfg(feature = "e1000e-timings")]
        if timed {
            super::timings::published();
        }
        Ok(())
    }

    pub(super) fn stop(&mut self, pages: &mut [DmaSegment]) -> bool {
        let at = self.at();
        let fenced = self.lease.disable_bus_master_for_retirement();
        let reset = self.reset();
        if let Err(reason) = fenced {
            warn!("e1000e: {at} retirement fence refused: {reason}");
            return false;
        }
        if !iommu::release_candidate(&self.lease, pages) {
            warn!("e1000e: {at} DMA retirement quarantined");
            return false;
        }
        if let Err(reason) = reset {
            warn!("e1000e: {at} retirement reset refused: {reason}");
            return false;
        }
        true
    }

    pub(super) fn quarantine(self) {
        pci::retain_failed_release(self.lease);
        for mapping in [self.registers, self.table] {
            pci::retain_mapping(pci::MappingQuarantine::Bar {
                _bar: mapping.into_releasable(),
            });
        }
    }
}

fn clock_ns() -> Option<u64> {
    time::is_calibrated().then(time::now_ns)
}

fn discover_msix(lease: &pci::Device, function: &Function) -> Option<Msix> {
    if lease.identity() != e1000e::PCI_ID {
        return None;
    }
    let at = function.at;
    let config = |offset| at.at(offset).and_then(read);
    let mut capabilities = Capabilities::open(function.header, config).ok()?;
    let mut msix = None;
    while let Some(capability) = capabilities.next(config).ok()? {
        if capability.id() == Msix::ID {
            if msix.is_some() {
                return None;
            }
            msix = Some(Msix::read(capability, config, |bar| lease.window(usize::from(bar))).ok()?);
        }
    }
    msix
}

fn retire_bar(context: &mut ThreadContext, mapping: MappedBar) -> bool {
    match mem::unmap_mapped_pci_bar_exact(context, mapping) {
        mem::MappedPciBarRetirement::Retired => true,
        mem::MappedPciBarRetirement::Quarantined => false,
        mem::MappedPciBarRetirement::Retained(mapping) => {
            pci::retain_mapping(pci::MappingQuarantine::Bar {
                _bar: mapping.into_releasable(),
            });
            false
        }
    }
}

fn release(lease: pci::Device, reusable: bool) {
    if reusable {
        if let Some((_, retained)) = lease.release().into_retained() {
            pci::retain_failed_release(retained);
        }
    } else {
        pci::retain_failed_release(lease);
    }
}
