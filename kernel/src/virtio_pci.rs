use core::fmt;

use acpi_tables::Sdt;
use boot_record::{Fact, Record};
use pci_config::Address;
use timebase::PollLimit;
use virtio::{Device, Notification, Transport, common};
use wost::arch::current::{cpu, pci as config};
use wost::mmio::MmioError;

use crate::pci::{self, ClaimError, Function, MemoryBarAdmission, ProbeRecoveryOutcome};
use crate::thread::ThreadContext;
use crate::{info, mem, time, warn};

mod queues;

use queues::Profile;

pub(crate) use queues::driver;

pub(crate) fn discover(context: &mut ThreadContext, dma_ready: bool, rsdp: Option<u64>) {
    let scratch = rsdp.and_then(block_scratch);
    let _ = pci::enumerate(|function| {
        let (vendor, product) = function.identity();
        let Some(kind) = Device::from_pci(vendor, product) else {
            return;
        };
        inspect(
            context,
            function,
            kind,
            dma_ready,
            scratch == Some(function.at),
        );
    });
}

fn block_scratch(rsdp: u64) -> Option<Address> {
    if cpu::dma_handoff_platform() != Some(cpu::DmaHandoffPlatform::QemuTcg) {
        return None;
    }
    let bytes = crate::acpi::find_unique_table(rsdp, Sdt::BLOCK_SCRATCH).ok()?;
    let [bus, device, function, 0] = bytes.get(Sdt::LEN..)? else {
        return None;
    };
    if bytes[8] != 1 {
        return None;
    }
    Address::new(*bus, *device, *function, 0)
}

fn inspect(
    context: &mut ThreadContext,
    function: &Function,
    kind: Device,
    dma_ready: bool,
    scratch: bool,
) {
    let at = function.at;
    let mut device = match pci::lease(at) {
        Ok(device) => device,
        Err(error) => {
            refused(at, error);
            return;
        }
    };
    if device.identity() != function.identity() {
        warn!("virtio: {at} pci identity changed during discovery");
        let _released = release(device);
        return;
    }
    let transport = match Transport::discover(
        kind,
        function.header,
        |offset| at.at(offset).and_then(config::read),
        |bar| device.window(usize::from(bar)),
    ) {
        Ok(transport) => transport,
        Err(reason) => {
            warn!("virtio: {at} {kind} transport refused: {reason}");
            let _released = release(device);
            return;
        }
    };
    let (driver, profile) = match kind {
        Device::Block => (&driver::BLOCK, Profile::Block { writable: scratch }),
        Device::Network => (&driver::NETWORK, Profile::Network),
    };
    match probe(context, &mut device, kind, transport, dma_ready, profile) {
        Discovery::Ready { queues, driver_bar } => {
            if let Some(mapping) = driver_bar {
                driver.register(context, device, mapping, transport, queues, profile);
            } else if !release(device) {
                return;
            }
            report(at, kind, transport, queues);
        }
        Discovery::Refused => {
            let _released = release(device);
        }
        Discovery::Retained => pci::retain_failed_release(device),
    }
}

fn release(device: pci::Device) -> bool {
    let at = device.at();
    if let Some((reason, retained)) = device.release().into_retained() {
        warn!("virtio: {at} pci lease return refused: {reason}");
        pci::retain_failed_release(retained);
        false
    } else {
        true
    }
}

#[derive(Debug)]
enum Discovery {
    Ready {
        queues: Queues,
        driver_bar: Option<(config::MappedBar, usize)>,
    },
    Refused,
    Retained,
}

fn probe(
    context: &mut ThreadContext,
    device: &mut pci::Device,
    kind: Device,
    transport: Transport,
    dma_ready: bool,
    profile: Profile,
) -> Discovery {
    let at = device.at();
    let bar = usize::from(transport.common.bar());
    let Some(base) = transport.common.offset_for(0, common::BYTES) else {
        return Discovery::Refused;
    };
    let mut mapping = match pci::open_memory_bar(device, context, bar) {
        MemoryBarAdmission::Admitted(mapping) => mapping,
        MemoryBarAdmission::Refused => return Discovery::Refused,
        MemoryBarAdmission::Quarantined => return Discovery::Retained,
    };
    let queues = match device.verify_bus_master_fence() {
        Ok(()) => {
            let mut registers = Common {
                mapping: &mut mapping,
                base,
            };
            let result = registers.probe(kind, transport.notify);
            let reset = registers.reset();
            match (result, reset) {
                (Ok(queues), Ok(())) => Some(queues),
                (result, reset) => {
                    if let Err(reason) = result {
                        warn!("virtio: {at} {kind} initialization refused: {reason}");
                    }
                    if let Err(reason) = reset {
                        warn!("virtio: {at} {kind} final reset refused: {reason}");
                    }
                    None
                }
            }
        }
        Err(reason) => {
            warn!("virtio: {at} bus-master fence refused: {reason}");
            None
        }
    };
    if let Some(queues) = queues
        && dma_ready
        && transport.msix.is_some()
        && profile.supports(queues.features)
        && queues.first_depth >= profile.depth()
        && queues
            .second_depth
            .is_none_or(|depth| depth >= profile.depth())
    {
        return Discovery::Ready {
            queues,
            driver_bar: Some((mapping, base)),
        };
    }
    if !retire_bar(context, at, bar, mapping) {
        return Discovery::Retained;
    }
    match queues {
        Some(queues) => Discovery::Ready {
            queues,
            driver_bar: None,
        },
        None => Discovery::Refused,
    }
}

fn retire_bar(
    context: &mut ThreadContext,
    at: Address,
    bar: usize,
    mapping: config::MappedBar,
) -> bool {
    match mem::unmap_mapped_pci_bar_exact(context, mapping) {
        mem::MappedPciBarRetirement::Retired => true,
        mem::MappedPciBarRetirement::Quarantined => {
            warn!("virtio: {at} BAR{bar} retirement was quarantined");
            false
        }
        mem::MappedPciBarRetirement::Retained(mapping) => {
            warn!("virtio: {at} BAR{bar} mapping could not be retired");
            pci::retain_mapping(pci::MappingQuarantine::Bar {
                _bar: mapping.into_releasable(),
            });
            false
        }
    }
}

#[derive(Debug)]
struct Common<'bar> {
    mapping: &'bar mut config::MappedBar,
    base: usize,
}

#[derive(Clone, Copy, Debug)]
struct Queues {
    count: u16,
    first_depth: u16,
    second_depth: Option<u16>,
    features: u64,
}

#[derive(Clone, Copy, Debug)]
enum ProbeError {
    Access(MmioError),
    Reset,
    Features(u64),
    Status(u8),
    Queue(u16),
}

impl From<MmioError> for ProbeError {
    fn from(error: MmioError) -> Self {
        Self::Access(error)
    }
}

impl fmt::Display for ProbeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Access(error) => write!(formatter, "{error}"),
            Self::Reset => formatter.write_str("device reset timed out"),
            Self::Features(required) => write!(
                formatter,
                "the device lacks required features {required:#x}"
            ),
            Self::Status(status) => write!(
                formatter,
                "feature negotiation returned status {status:#04x}"
            ),
            Self::Queue(index) => write!(formatter, "queue {index} has invalid configuration"),
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Queue {
    depth: u16,
    notify_offset: usize,
}

impl Common<'_> {
    fn reset(&mut self) -> Result<(), ProbeError> {
        let status = self.base + common::DEVICE_STATUS;
        self.mapping.write_u8(status, 0)?;
        let mut limit = PollLimit::after_ms(clock_ns(), 100, 100_000);
        while limit.permit(clock_ns()) {
            if self.mapping.read_u8(status)? == 0 {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err(ProbeError::Reset)
    }

    fn probe(&mut self, kind: Device, notify: Notification) -> Result<Queues, ProbeError> {
        let features = self.negotiate(common::VERSION_1, common::ACCESS_PLATFORM)?;
        let count = self.mapping.read_u16(self.base + common::NUM_QUEUES)?;
        let first_depth = self.queue(0, count, notify)?.depth;
        let second_depth = match kind {
            Device::Network => Some(self.queue(1, count, notify)?.depth),
            Device::Block => None,
        };
        Ok(Queues {
            count,
            first_depth,
            second_depth,
            features,
        })
    }

    fn negotiate(&mut self, required: u64, optional: u64) -> Result<u64, ProbeError> {
        self.reset()?;
        let status = self.base + common::DEVICE_STATUS;
        let started = common::ACKNOWLEDGE | common::DRIVER;
        self.mapping.write_u8(status, common::ACKNOWLEDGE)?;
        self.mapping.write_u8(status, started)?;
        let features = self.features()?;
        if features & required != required {
            return Err(ProbeError::Features(required));
        }
        self.accept_features(required | features & optional)?;
        let negotiated = started | common::FEATURES_OK;
        self.mapping.write_u8(status, negotiated)?;
        let active = self.mapping.read_u8(status)?;
        if active & (negotiated | common::NEEDS_RESET | common::FAILED) != negotiated {
            return Err(ProbeError::Status(active));
        }
        Ok(features)
    }

    fn features(&mut self) -> Result<u64, MmioError> {
        let select = self.base + common::DEVICE_FEATURE_SELECT;
        let feature = self.base + common::DEVICE_FEATURE;
        self.mapping.write_u32(select, 0)?;
        let low = self.mapping.read_u32(feature)?;
        self.mapping.write_u32(select, 1)?;
        let high = self.mapping.read_u32(feature)?;
        Ok(u64::from(low) | u64::from(high) << 32)
    }

    fn accept_features(&mut self, features: u64) -> Result<(), MmioError> {
        let select = self.base + common::DRIVER_FEATURE_SELECT;
        let feature = self.base + common::DRIVER_FEATURE;
        self.mapping.write_u32(select, 0)?;
        self.mapping.write_u32(feature, features as u32)?;
        self.mapping.write_u32(select, 1)?;
        self.mapping.write_u32(feature, (features >> 32) as u32)
    }

    fn queue(&mut self, index: u16, count: u16, notify: Notification) -> Result<Queue, ProbeError> {
        if index >= count {
            return Err(ProbeError::Queue(index));
        }
        self.mapping
            .write_u16(self.base + common::QUEUE_SELECT, index)?;
        let depth = self.mapping.read_u16(self.base + common::QUEUE_SIZE)?;
        let enabled = self.mapping.read_u16(self.base + common::QUEUE_ENABLE)?;
        let doorbell = self
            .mapping
            .read_u16(self.base + common::QUEUE_NOTIFY_OFFSET)?;
        let Some(notify_offset) = u32::from(doorbell)
            .checked_mul(notify.multiplier)
            .and_then(|relative| notify.region.offset_for(relative, 2))
        else {
            return Err(ProbeError::Queue(index));
        };
        if !depth.is_power_of_two() || enabled != 0 {
            return Err(ProbeError::Queue(index));
        }
        Ok(Queue {
            depth,
            notify_offset,
        })
    }
}

fn clock_ns() -> Option<u64> {
    time::is_calibrated().then(time::now_ns)
}

fn refused(at: Address, error: ClaimError) {
    warn!("virtio: {at} pci lease refused: {error}");
    if let ClaimError::ProbeRestore(recovery) = error {
        match recovery.retry() {
            ProbeRecoveryOutcome::Recovered => {}
            ProbeRecoveryOutcome::FunctionRetained => {
                warn!("virtio: {at} restored function remains claimed");
            }
            ProbeRecoveryOutcome::Refused(failure) => {
                warn!(
                    "virtio: {at} pci restoration remains uncertain: {:?}",
                    failure.reason()
                );
                pci::retain_failed_probe(failure.into_recovery());
            }
        }
    }
}

fn report(at: Address, kind: Device, transport: Transport, queues: Queues) {
    let Transport {
        common,
        notify,
        isr,
        device,
        msix,
    } = transport;
    let vectors = msix.map_or(0, pci_config::Msix::vectors);
    let region = notify.region;
    let multiplier = notify.multiplier;
    info!(
        "virtio: {at} {kind}, common {common}, notify {region} x{multiplier}, isr {isr}, config {device:?}, {vectors} MSI-X vectors"
    );
    let Queues {
        count,
        first_depth,
        second_depth,
        features,
    } = queues;
    info!(
        "virtio: {at} {kind} accepted VirtIO 1.0, offered {features:#018x}, {count} queues, queue 0 depth {first_depth}, queue 1 depth {second_depth:?}"
    );
    let fact = match kind {
        Device::Network => Fact::VirtioNetworkTransport,
        Device::Block => Fact::VirtioBlockTransport,
    };
    info!("{}", Record::Fact(fact));
}
