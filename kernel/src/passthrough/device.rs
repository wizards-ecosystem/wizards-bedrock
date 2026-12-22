use core::fmt;
use core::sync::atomic::Ordering;

use guest_cpu::device::{Messages, place};
use native_abi::guest::{DEVICE_WINDOW, DEVICE_WINDOW_BYTES, DeviceBar, DeviceFacts};
use pci_config::{
    Address, BARS, Bar, Capabilities, FunctionLevelReset, HeaderType, MemoryBarRange, Msix,
    MsixControl, Window, header, is_assignable,
};
use timebase::PollLimit;
use wost::arch::current::pci::{FunctionReset, MappedBar, read};
use wost::arch::current::vmx::{Guest, Refusal};
use wost::arch::current::{paging, percpu};

use super::{LINE, Line, WAITING};
use crate::arch::current::vector;
use crate::pci::{self, Function, MemoryBarAdmission};
use crate::queue::QueueRef;
use crate::thread::ThreadContext;
use crate::{iommu, time, warn};

const PAGE: u32 = 4096;
const SUBSYSTEM: u16 = 0x2c;
// What a function gets to end its requests, to come back from a reset, and to answer after it.
const PENDING_MS: u64 = 100;
const RESET_MS: u64 = 100;
const ANSWER_MS: u64 = 1000;

pub(super) struct Device {
    lease: pci::Device,
    // In the interrupt line while a guest has the device.
    table: Option<MappedBar>,
    msix: Msix,
    level: FunctionLevelReset,
    fresh: Option<FunctionReset>,
    facts: DeviceFacts,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Error {
    Reset,
    Isolation,
    Interrupt,
    Admission,
    Memory,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Reset => "no reset since its last use",
            Self::Isolation => "DMA isolation refused",
            Self::Interrupt => "MSI-X routing refused",
            Self::Admission => "PCI bus mastering refused",
            Self::Memory => "the guest cannot map its registers",
        })
    }
}

impl Device {
    pub(super) fn claim(context: &mut ThreadContext, function: &Function) -> Option<Self> {
        let at = function.at;
        let level = level_reset(function)?;
        let mut lease = pci::lease(at).ok()?;
        let Some((msix, facts)) = describe(&lease, function) else {
            pci::return_lease(lease, true);
            return None;
        };
        let table = match pci::open_memory_bar(&mut lease, context, usize::from(msix.table().bar()))
        {
            MemoryBarAdmission::Admitted(table) => table,
            other => {
                pci::return_lease(lease, matches!(other, MemoryBarAdmission::Refused));
                return None;
            }
        };
        let mut device = Self {
            lease,
            table: Some(table),
            msix,
            level,
            fresh: None,
            facts,
        };
        if !device.reset() {
            warn!("passthrough: {at} does not reset");
            device.quarantine();
            return None;
        }
        Some(device)
    }

    pub(super) const fn at(&self) -> Address {
        self.lease.at()
    }

    pub(super) const fn identity(&self) -> (u16, u16) {
        self.lease.identity()
    }

    pub(super) const fn facts(&self) -> DeviceFacts {
        self.facts
    }

    fn reset(&mut self) -> bool {
        self.fresh = None;
        let mut limit = PollLimit::after_ms(clock_ns(), PENDING_MS, 100_000);
        let resetting = loop {
            match self.lease.begin_reset(self.level) {
                Ok(Some(resetting)) => break resetting,
                Ok(None) if limit.permit(clock_ns()) => core::hint::spin_loop(),
                Ok(None) | Err(_) => return false,
            }
        };
        let mut limit = PollLimit::after_ms(clock_ns(), RESET_MS, 20_000_000);
        while limit.permit(clock_ns()) {
            core::hint::spin_loop();
        }
        let mut limit = PollLimit::after_ms(clock_ns(), ANSWER_MS, 1_000_000);
        loop {
            match self.lease.finish_reset(&resetting) {
                Ok(Some(fresh)) => {
                    self.fresh = Some(fresh);
                    return true;
                }
                Ok(None) if limit.permit(clock_ns()) => core::hint::spin_loop(),
                Ok(None) | Err(_) => return false,
            }
        }
    }

    pub(super) fn start(
        &mut self,
        context: &mut ThreadContext,
        guest: &mut Guest,
        queue: QueueRef,
        generation: u64,
    ) -> Result<(), Error> {
        let fresh = self.fresh.take().ok_or(Error::Reset)?;
        let table = self.table.as_mut().ok_or(Error::Interrupt)?;
        let here = percpu::processor();
        let (_, destination) = percpu::online_targets()
            .find(|(processor, _)| *processor == here)
            .ok_or(Error::Interrupt)?;
        for (index, bar) in self.facts.bars.iter().enumerate() {
            if bar.bytes != 0 {
                show(context, guest, &self.lease, self.msix, index, *bar)?;
            }
        }
        if !matches!(
            iommu::establish(&self.lease),
            iommu::EstablishOutcome::Established
        ) {
            return Err(Error::Isolation);
        }
        let message = {
            let mut fabric = iommu::installed();
            let mut isolation = fabric.space(self.lease.at()).ok_or(Error::Isolation)?;
            isolation.map_guest(guest).map_err(|_| Error::Isolation)?;
            let message = isolation
                .route_interrupts(vector::PASSTHROUGH, &[destination])
                .map_err(|_| Error::Interrupt)?
                .next()
                .ok_or(Error::Interrupt)?;
            let domain = isolation.domain().ok_or(Error::Isolation)?;
            let interrupts = isolation.interrupt_isolation().ok_or(Error::Isolation)?;
            iommu::admit_upstream_bus_master(&domain, &interrupts).map_err(|_| Error::Admission)?;
            self.lease
                .admit_reset_bus_master(fresh, table, domain, interrupts)
                .map_err(|_| Error::Admission)?;
            message
        };
        self.lease
            .set_msix(self.msix, MsixControl::Masked)
            .ok_or(Error::Interrupt)?;
        pci::program_messages(table, self.msix, core::iter::once(message))
            .ok_or(Error::Interrupt)?;
        *LINE.lock_leaf() = self.table.take().map(|table| Line {
            function: self.lease.at(),
            table,
            msix: self.msix,
            generation,
            queue,
            messages: Messages::new(time::now_ns()),
        });
        self.lease
            .set_msix(self.msix, MsixControl::Enabled)
            .ok_or(Error::Interrupt)
    }

    // `false` leaves the device, and whatever memory it was lent, out of use.
    pub(super) fn stop(&mut self, guest: &mut Guest) -> bool {
        let at = self.at();
        guest.unmap_devices(DEVICE_WINDOW, DEVICE_WINDOW_BYTES);
        let line = LINE.lock_leaf().take();
        if let Some(line) = line {
            self.table = Some(line.table);
        }
        WAITING.store(0, Ordering::SeqCst);
        if let Err(reason) = self.lease.disable_bus_master_for_retirement() {
            warn!("passthrough: {at} retirement fence refused: {reason}");
            return false;
        }
        let reset = self.reset();
        if !iommu::release_guest(&self.lease, guest) {
            warn!("passthrough: {at} DMA retirement quarantined");
            return false;
        }
        if !reset {
            warn!("passthrough: {at} retirement reset refused");
        }
        reset
    }

    pub(super) fn quarantine(self) {
        pci::retain_failed_release(self.lease);
        if let Some(table) = self.table {
            pci::retain_mapping(pci::MappingQuarantine::Bar {
                _bar: table.into_releasable(),
            });
        }
    }
}

// The pages with the message table or its pending bits stay out of the guest's reach.
fn show(
    context: &mut ThreadContext,
    guest: &mut Guest,
    lease: &pci::Device,
    msix: Msix,
    index: usize,
    bar: DeviceBar,
) -> Result<(), Error> {
    let window = lease.window(index).ok_or(Error::Memory)?;
    let Bar::Memory { address, .. } = window.bar else {
        return Err(Error::Memory);
    };
    let range = paging::admit_device_range(address, window.size).map_err(|_| Error::Memory)?;
    let shown = |offset: u64| {
        u32::try_from(offset)
            .ok()
            .and_then(|offset| MemoryBarRange::checked(index as u8, offset, PAGE, window))
            .is_some_and(|page| !msix.overlaps(page))
    };
    guest
        .map_device(context, bar.register & !0xf, &range, shown)
        .map_err(|refusal| match refusal {
            Refusal::NoMemory => Error::Memory,
            _ => Error::Isolation,
        })
}

fn level_reset(function: &Function) -> Option<FunctionLevelReset> {
    let at = function.at;
    let near = at.bus() == 0
        || pci::topology_upstream_bridge(at.bus()).is_some_and(|bridge| {
            let word = bridge.at(header::HEADER_TYPE).and_then(read);
            let shared = word
                .is_none_or(|word| HeaderType::from_bits((word >> 16) as u8).is_multifunction());
            bridge.bus() == 0 && bridge.function() == 0 && !shared
        });
    if !is_assignable(at, function.header, function.class, near) {
        return None;
    }
    let config = |offset| at.at(offset).and_then(read);
    let mut capabilities = Capabilities::open(function.header, config).ok()?;
    let (mut level, mut messages) = (None, false);
    while let Some(capability) = capabilities.next(config).ok()? {
        messages |= capability.id() == Msix::ID;
        level = level.or_else(|| FunctionLevelReset::read(capability, config));
    }
    level.filter(|_| messages)
}

fn describe(lease: &pci::Device, function: &Function) -> Option<(Msix, DeviceFacts)> {
    let at = function.at;
    let config = |offset| at.at(offset).and_then(read);
    if lease.identity() != function.identity() || lease.verify_bus_master_fence().is_err() {
        return None;
    }
    let mut capabilities = Capabilities::open(function.header, config).ok()?;
    let msix = loop {
        let capability = capabilities.next(config).ok()??;
        if capability.id() == Msix::ID {
            break Msix::read(capability, config, |bar| lease.window(usize::from(bar))).ok()?;
        }
    };
    let windows = core::array::from_fn(|index| lease.window(index));
    for window in windows.iter().flatten() {
        if let Bar::Memory { address, .. } = window.bar {
            paging::admit_device_range(address, window.size).ok()?;
        }
    }
    let bars = place_bars(windows)?;
    Some((
        msix,
        DeviceFacts {
            identity: config(header::VENDOR)?,
            class: config(header::CLASS)?,
            subsystem: config(SUBSYSTEM)?,
            bars,
        },
    ))
}

// Refuses a port BAR. A register holds the type bits of its BAR below the address.
fn place_bars(windows: [Option<Window>; BARS]) -> Option<[DeviceBar; BARS]> {
    let mut bars = [DeviceBar::default(); BARS];
    for (placed, window) in bars.iter_mut().zip(windows) {
        match window.map(|window| (window.bar, window.size)) {
            None | Some((Bar::Absent, _)) => {}
            Some((Bar::Io { .. }, _) | (_, 0)) => return None,
            Some((
                Bar::Memory {
                    wide, prefetchable, ..
                },
                bytes,
            )) => {
                let register = u64::from(wide) << 2 | u64::from(prefetchable) << 3;
                *placed = DeviceBar { register, bytes };
            }
        }
    }
    let at = place(
        bars.map(|bar| bar.bytes),
        DEVICE_WINDOW,
        DEVICE_WINDOW_BYTES,
    )?;
    for (bar, at) in bars.iter_mut().zip(at) {
        bar.register |= at;
    }
    Some(bars)
}

fn clock_ns() -> Option<u64> {
    time::is_calibrated().then(time::now_ns)
}
