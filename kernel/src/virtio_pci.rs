use boot_record::{Fact, Record};
use virtio::{Device, Transport};
use wost::arch::current::pci as config;

use crate::pci::{self, ClaimError, Function, ProbeRecoveryOutcome};
use crate::{info, warn};

pub(crate) fn discover() {
    let _ = pci::enumerate(|function| {
        let (vendor, product) = function.identity();
        let Some(kind) = Device::from_pci(vendor, product) else {
            return;
        };
        inspect(function, kind);
    });
}

fn inspect(function: &Function, kind: Device) {
    let at = function.at;
    let device = match pci::lease(at) {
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
    if let Some((reason, retained)) = device.release().into_retained() {
        warn!("virtio: {at} pci lease return refused: {reason}");
        pci::retain_failed_release(retained);
        return;
    }
    match transport {
        Some(Ok(transport)) => report(at, kind, transport),
        Some(Err(reason)) => warn!("virtio: {at} {kind} transport refused: {reason}"),
        None => warn!("virtio: {at} pci identity changed during discovery"),
    }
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

fn report(at: pci_config::Address, kind: Device, transport: Transport) {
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
    let fact = match kind {
        Device::Network => Fact::VirtioNetworkTransport,
        Device::Block => Fact::VirtioBlockTransport,
    };
    info!("{}", Record::Fact(fact));
}
