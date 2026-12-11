use alloc::vec::Vec;

use acpi_tables::{Mcfg, Sdt};
use boot_record::{Fact, Record};
use pci_config::EcamWindow;
use wost::arch::current::pci::{self, EcamMapping};

use super::{MappingQuarantine, retain_mapping};
use crate::thread::ThreadContext;
use crate::{acpi, info, mem, warn};

pub(crate) fn activate_ecam(context: &mut ThreadContext, rsdp: u64) {
    let table = match acpi::find_unique_table(rsdp, Sdt::MCFG) {
        Ok(table) => table,
        Err(acpi::TableError::Missing) => return,
        Err(reason) => {
            warn!("pci: MCFG unavailable: {reason}");
            return;
        }
    };
    let mcfg = match Mcfg::new(&table) {
        Ok(mcfg) => mcfg,
        Err(reason) => {
            warn!("pci: MCFG refused: {reason}");
            return;
        }
    };

    let segment_zero = || mcfg.allocations().filter(|window| window.segment == 0);
    let windows = segment_zero().count();
    if windows == 0 {
        return;
    }
    let mut mapped = Vec::new();
    if windows > super::MAX_BUSES || mapped.try_reserve_exact(windows).is_err() {
        warn!("pci: cannot hold {windows} segment-zero ECAM windows");
        return;
    }
    for allocation in segment_zero() {
        let Some(window) =
            EcamWindow::new(allocation.base, allocation.first_bus, allocation.last_bus)
        else {
            warn!(
                "pci: malformed ECAM window for buses {:#04x}..={:#04x}",
                allocation.first_bus, allocation.last_bus
            );
            retire(context, mapped);
            return;
        };
        let Some(mapping) = map(context, window) else {
            retire(context, mapped);
            return;
        };
        mapped.push(mapping);
    }
    match pci::install_ecam(mapped) {
        Ok(()) => {
            info!("pci: ECAM active on {windows} segment-zero bus window(s)");
            info!("{}", Record::Fact(Fact::PciEcam));
        }
        Err((reason, rejected)) => {
            warn!("pci: ECAM installation refused: {reason}");
            retire(context, rejected);
        }
    }
}

fn map(context: &mut ThreadContext, window: EcamWindow) -> Option<EcamMapping> {
    let physical = window.physical();
    let mapping = match mem::map_device(context, physical, window.bytes()) {
        Some(Ok(mapping)) => mapping,
        Some(Err(reason)) => {
            warn!("pci: ECAM window at {physical:#x} refused: {reason}");
            return None;
        }
        None => {
            warn!("pci: ECAM window at {physical:#x} has no active address space");
            return None;
        }
    };
    match EcamMapping::claim(window, mapping) {
        Ok(mapping) => Some(mapping),
        Err(mapping) => {
            warn!("pci: ECAM window at {physical:#x} lost mapping authority");
            retain_mapping(MappingQuarantine::Unclaimed { _mapping: mapping });
            None
        }
    }
}

fn retire(context: &mut ThreadContext, mappings: Vec<EcamMapping>) {
    for mapping in mappings {
        if let mem::DeviceRetirement::Retained(region) =
            mem::unmap_device_exact(context, mapping.into_region())
        {
            warn!("pci: refused ECAM window could not be unmapped");
            retain_mapping(MappingQuarantine::Registers { _region: region });
        }
    }
}
