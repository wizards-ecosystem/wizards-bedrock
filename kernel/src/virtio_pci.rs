use core::fmt;

use boot_record::{Fact, Record};
use timebase::PollLimit;
use virtio::{Device, Notification, Transport, common};
use wost::arch::current::pci as config;
use wost::mmio::MmioError;

use crate::pci::{self, ClaimError, Function, MemoryBarAdmission, ProbeRecoveryOutcome};
use crate::thread::ThreadContext;
use crate::{info, mem, time, warn};

pub(crate) fn discover(context: &mut ThreadContext) {
    let _ = pci::enumerate(|function| {
        let (vendor, product) = function.identity();
        let Some(kind) = Device::from_pci(vendor, product) else {
            return;
        };
        inspect(context, function, kind);
    });
}

fn inspect(context: &mut ThreadContext, function: &Function, kind: Device) {
    let at = function.at;
    let mut device = match pci::lease(at) {
        Ok(device) => device,
        Err(error) => {
            refused(at, error);
            return;
        }
    };
    let transport = (device.identity() == function.identity()).then(|| {
        Transport::discover(
            kind,
            function.header,
            |offset| at.at(offset).and_then(config::read),
            |bar| device.window(usize::from(bar)),
        )
    });
    let discovered = match transport {
        Some(Ok(transport)) => {
            probe(context, &mut device, kind, transport).map(|queues| (transport, queues))
        }
        Some(Err(reason)) => {
            warn!("virtio: {at} {kind} transport refused: {reason}");
            None
        }
        None => {
            warn!("virtio: {at} pci identity changed during discovery");
            None
        }
    };
    if let Some((reason, retained)) = device.release().into_retained() {
        warn!("virtio: {at} pci lease return refused: {reason}");
        pci::retain_failed_release(retained);
        return;
    }
    if let Some((transport, queues)) = discovered {
        report(at, kind, transport, queues);
    }
}

fn probe(
    context: &mut ThreadContext,
    device: &mut pci::Device,
    kind: Device,
    transport: Transport,
) -> Option<Queues> {
    let at = device.at();
    let bar = usize::from(transport.common.bar());
    let base = transport.common.offset_for(0, common::BYTES)?;
    let mut mapping = match pci::open_memory_bar(device, context, bar) {
        MemoryBarAdmission::Admitted(mapping) => mapping,
        MemoryBarAdmission::Refused | MemoryBarAdmission::Quarantined => return None,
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
    match mem::unmap_mapped_pci_bar_exact(context, mapping) {
        mem::MappedPciBarRetirement::Retired => queues,
        mem::MappedPciBarRetirement::Quarantined => {
            warn!("virtio: {at} BAR{bar} retirement was quarantined");
            None
        }
        mem::MappedPciBarRetirement::Retained(mapping) => {
            warn!("virtio: {at} BAR{bar} mapping could not be retired");
            pci::retain_bar(pci::BarQuarantine::Releasable {
                _bar: mapping.into_releasable(),
            });
            None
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
    Version,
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
            Self::Version => formatter.write_str("the device did not offer VirtIO 1.0"),
            Self::Status(status) => write!(
                formatter,
                "feature negotiation returned status {status:#04x}"
            ),
            Self::Queue(index) => write!(formatter, "queue {index} has invalid configuration"),
        }
    }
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
        self.reset()?;
        let status = self.base + common::DEVICE_STATUS;
        let started = common::ACKNOWLEDGE | common::DRIVER;
        self.mapping.write_u8(status, common::ACKNOWLEDGE)?;
        self.mapping.write_u8(status, started)?;
        let features = self.features()?;
        if features & common::VERSION_1 == 0 {
            return Err(ProbeError::Version);
        }
        self.accept_features(common::VERSION_1)?;
        let negotiated = started | common::FEATURES_OK;
        self.mapping.write_u8(status, negotiated)?;
        let active = self.mapping.read_u8(status)?;
        if active & (negotiated | common::NEEDS_RESET | common::FAILED) != negotiated {
            return Err(ProbeError::Status(active));
        }
        let count = self.mapping.read_u16(self.base + common::NUM_QUEUES)?;
        let first_depth = self.queue(0, count, notify)?;
        let second_depth = match kind {
            Device::Network => Some(self.queue(1, count, notify)?),
            Device::Block => None,
        };
        Ok(Queues {
            count,
            first_depth,
            second_depth,
            features,
        })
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

    fn queue(&mut self, index: u16, count: u16, notify: Notification) -> Result<u16, ProbeError> {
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
        let notify_offset = u32::from(doorbell)
            .checked_mul(notify.multiplier)
            .and_then(|relative| notify.region.offset_for(relative, 2));
        if !depth.is_power_of_two() || enabled != 0 || notify_offset.is_none() {
            return Err(ProbeError::Queue(index));
        }
        Ok(depth)
    }
}

fn clock_ns() -> Option<u64> {
    time::is_calibrated().then(time::now_ns)
}

fn refused(at: pci_config::Address, error: ClaimError) {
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

fn report(at: pci_config::Address, kind: Device, transport: Transport, queues: Queues) {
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
