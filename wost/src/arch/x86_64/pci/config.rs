use alloc::vec::Vec;
use core::fmt;

use pci_config::{Address, CommandAccess, EcamWindow, HeaderType, header, is_absent};

use crate::arch::current::paging::{DeviceMapping, ReleasableDevice};

use super::super::port::Port;

pub(super) type LegacyPorts = (Port<u32>, Port<u32>);

#[derive(Debug)]
pub(super) struct Access {
    pub(super) ports: Option<LegacyPorts>,
    ecam: Vec<EcamMapping>,
}

impl Access {
    pub(super) const fn new() -> Self {
        Self {
            ports: None,
            ecam: Vec::new(),
        }
    }

    pub(super) fn has_ecam(&self) -> bool {
        !self.ecam.is_empty()
    }

    pub(super) fn install(
        &mut self,
        mappings: Vec<EcamMapping>,
    ) -> Result<(), (EcamRefusal, Vec<EcamMapping>)> {
        let Some(ports) = self.ports.as_mut() else {
            return Err((EcamRefusal::LegacyUnavailable, mappings));
        };
        for (index, mapping) in mappings.iter().enumerate() {
            if mappings[..index]
                .iter()
                .any(|other| mapping.window.overlaps(other.window))
            {
                return Err((EcamRefusal::Overlap, mappings));
            }
            if let Err(reason) = mapping.verify(ports) {
                return Err((reason, mappings));
            }
        }
        self.ecam = mappings;
        Ok(())
    }

    pub(super) fn read(&mut self, address: Address) -> Option<u32> {
        if let Some((registers, offset)) = self.ecam_register(address) {
            return registers.read_u32(offset).ok();
        }
        Some(legacy_read(self.ports.as_mut()?, address))
    }

    pub(super) fn write_bar(&mut self, address: Address, value: u32) -> Option<u32> {
        if let Some((registers, offset)) = self.ecam_register(address) {
            registers.write_u32(offset, value).ok()?;
        } else {
            legacy_write(self.ports.as_mut()?, address, value);
        }
        Some(0)
    }

    pub(super) fn command(&mut self, address: Address, operation: CommandAccess) -> Option<u32> {
        match operation {
            CommandAccess::Read => self.read(address),
            CommandAccess::Write(value) => {
                if let Some((registers, offset)) = self.ecam_register(address) {
                    registers.write_u16(offset, value).ok()?;
                } else {
                    legacy_write(self.ports.as_mut()?, address, u32::from(value));
                }
                Some(0)
            }
        }
    }

    fn ecam_register(&mut self, address: Address) -> Option<(&mut ReleasableDevice, usize)> {
        self.ecam.iter_mut().find_map(|mapping| {
            let offset = mapping.window.offset(address)?;
            Some((&mut mapping.registers, offset))
        })
    }
}

fn legacy_read((select, data): &mut LegacyPorts, address: Address) -> u32 {
    Port::write(select, address.bits());
    Port::read(data)
}

fn legacy_write((select, data): &mut LegacyPorts, address: Address, value: u32) {
    Port::write(select, address.bits());
    Port::write(data, value);
}

#[derive(Debug)]
#[must_use = "the ECAM mapping owns its device window"]
pub struct EcamMapping {
    window: EcamWindow,
    registers: ReleasableDevice,
}

impl EcamMapping {
    pub fn claim(window: EcamWindow, mapping: DeviceMapping) -> Result<Self, DeviceMapping> {
        if !mapping.describes(window.physical(), window.bytes()) {
            return Err(mapping);
        }
        let registers = mapping.claim_releasable()?;
        Ok(Self { window, registers })
    }

    pub fn into_region(self) -> ReleasableDevice {
        self.registers
    }

    fn verify(&self, ports: &mut LegacyPorts) -> Result<(), EcamRefusal> {
        for bus in self.window.buses() {
            for device in 0..pci_config::DEVICES {
                for function in 0..pci_config::FUNCTIONS {
                    let Some(address) = Address::new(bus, device, function, header::VENDOR) else {
                        return Err(EcamRefusal::InvalidAddress);
                    };
                    if !self.agrees(ports, address) {
                        return Err(EcamRefusal::Mismatch(address));
                    }
                }
            }
        }
        Ok(())
    }

    fn agrees(&self, ports: &mut LegacyPorts, address: Address) -> bool {
        let Some(identity) = self.read(address) else {
            return false;
        };
        let legacy_identity = legacy_read(ports, address);
        if is_absent(identity as u16) && is_absent(legacy_identity as u16) {
            return true;
        }
        if identity != legacy_identity {
            return false;
        }
        let Some(header_at) = address.at(header::HEADER_TYPE) else {
            return false;
        };
        let header_bits = legacy_read(ports, header_at);
        if self.read(header_at).map(|bits| bits.to_le_bytes()[2])
            != Some(header_bits.to_le_bytes()[2])
        {
            return false;
        }
        let header = HeaderType::from_bits(header_bits.to_le_bytes()[2]);
        for (register, mask) in [
            (header::CLASS, u32::MAX),
            (header::COMMAND, u32::from(u16::MAX)),
        ] {
            let Some(at) = address.at(register) else {
                return false;
            };
            if self.read(at).map(|bits| bits & mask) != Some(legacy_read(ports, at) & mask) {
                return false;
            }
        }
        if header.is_bridge() {
            let Some(at) = address.at(header::BUS_NUMBERS) else {
                return false;
            };
            return self.read(at) == Some(legacy_read(ports, at));
        }
        true
    }

    fn read(&self, address: Address) -> Option<u32> {
        self.registers.read_u32(self.window.offset(address)?).ok()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EcamRefusal {
    Busy,
    LegacyUnavailable,
    Overlap,
    InvalidAddress,
    Mismatch(Address),
}

impl fmt::Display for EcamRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => formatter.write_str("PCI configuration is already in use"),
            Self::LegacyUnavailable => {
                formatter.write_str("legacy PCI configuration is unavailable")
            }
            Self::Overlap => formatter.write_str("firmware ECAM bus windows overlap"),
            Self::InvalidAddress => {
                formatter.write_str("ECAM verification reached an invalid PCI address")
            }
            Self::Mismatch(address) => write!(
                formatter,
                "ECAM disagrees with legacy configuration at {address}"
            ),
        }
    }
}
