#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use core::fmt;

use pci_config::{
    Capabilities, Capability, CapabilityError, HeaderType, MemoryBarRange, Msix, MsixError, Window,
};

const VENDOR: u16 = 0x1af4;
const VENDOR_CAPABILITY: u8 = 0x09;
const REGION_CAPABILITY_BYTES: u16 = 16;
const NOTIFY_CAPABILITY_BYTES: u16 = 20;

pub mod common {
    pub const BYTES: u32 = 56;
    pub const DEVICE_FEATURE_SELECT: usize = 0;
    pub const DEVICE_FEATURE: usize = 4;
    pub const DRIVER_FEATURE_SELECT: usize = 8;
    pub const DRIVER_FEATURE: usize = 12;
    pub const CONFIG_MSIX_VECTOR: usize = 16;
    pub const NUM_QUEUES: usize = 18;
    pub const DEVICE_STATUS: usize = 20;
    pub const CONFIG_GENERATION: usize = 21;
    pub const QUEUE_SELECT: usize = 22;
    pub const QUEUE_SIZE: usize = 24;
    pub const QUEUE_MSIX_VECTOR: usize = 26;
    pub const QUEUE_ENABLE: usize = 28;
    pub const QUEUE_NOTIFY_OFFSET: usize = 30;
    pub const QUEUE_DESCRIPTORS: usize = 32;
    pub const QUEUE_AVAILABLE: usize = 40;
    pub const QUEUE_USED: usize = 48;

    pub const ACKNOWLEDGE: u8 = 1;
    pub const DRIVER: u8 = 2;
    pub const DRIVER_OK: u8 = 4;
    pub const FEATURES_OK: u8 = 8;
    pub const NEEDS_RESET: u8 = 64;
    pub const FAILED: u8 = 128;
    pub const EVENT_IDX: u64 = 1 << 29;
    pub const VERSION_1: u64 = 1 << 32;
    pub const ACCESS_PLATFORM: u64 = 1 << 33;
    pub const NO_VECTOR: u16 = u16::MAX;
}

pub mod block;
pub mod net;
pub mod split;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Device {
    Network,
    Block,
}

impl Device {
    pub const fn from_pci(vendor: u16, device: u16) -> Option<Self> {
        match (vendor, device) {
            (VENDOR, 0x1041 | 0x1000) => Some(Self::Network),
            (VENDOR, 0x1042 | 0x1001) => Some(Self::Block),
            _ => None,
        }
    }
}

impl fmt::Display for Device {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network => formatter.write_str("network"),
            Self::Block => formatter.write_str("block"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Region {
    Common,
    Notify,
    Isr,
    Device,
}

impl Region {
    const fn from_type(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::Common),
            2 => Some(Self::Notify),
            3 => Some(Self::Isr),
            4 => Some(Self::Device),
            _ => None,
        }
    }

    const fn extent(self, device: Device) -> (u32, u32) {
        match self {
            Self::Common => (4, common::BYTES),
            Self::Notify => (2, 2),
            Self::Isr => (1, 1),
            Self::Device => (
                4,
                if matches!(device, Device::Block) {
                    8
                } else {
                    1
                },
            ),
        }
    }
}

impl fmt::Display for Region {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Common => formatter.write_str("common configuration"),
            Self::Notify => formatter.write_str("notification"),
            Self::Isr => formatter.write_str("interrupt status"),
            Self::Device => formatter.write_str("device configuration"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Configuration(CapabilityError),
    InvalidCapability(Region),
    MissingRegion(Region),
    DuplicateMsix,
    Msix(MsixError),
    Overlap,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Configuration(error) => write!(formatter, "{error}"),
            Self::InvalidCapability(region) => {
                write!(formatter, "invalid virtio {region} capability")
            }
            Self::MissingRegion(region) => {
                write!(formatter, "no usable virtio {region} memory range")
            }
            Self::DuplicateMsix => formatter.write_str("more than one MSI-X capability"),
            Self::Msix(error) => write!(formatter, "{error}"),
            Self::Overlap => formatter.write_str("virtio and interrupt register ranges overlap"),
        }
    }
}

impl core::error::Error for Error {}

impl From<CapabilityError> for Error {
    fn from(error: CapabilityError) -> Self {
        Self::Configuration(error)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Notification {
    pub region: MemoryBarRange,
    pub multiplier: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Transport {
    pub common: MemoryBarRange,
    pub notify: Notification,
    pub isr: MemoryBarRange,
    pub device: Option<MemoryBarRange>,
    pub msix: Option<Msix>,
}

impl Transport {
    pub fn discover(
        device: Device,
        header: HeaderType,
        mut read: impl FnMut(u16) -> Option<u32>,
        mut window: impl FnMut(u8) -> Option<Window>,
    ) -> Result<Self, Error> {
        let mut capabilities = Capabilities::open(header, &mut read)?;
        let mut regions = Regions::default();
        while let Some(capability) = capabilities.next(&mut read)? {
            match capability.id() {
                VENDOR_CAPABILITY => regions.add(device, capability, &mut read, &mut window)?,
                Msix::ID => {
                    if regions.msix.is_some() {
                        return Err(Error::DuplicateMsix);
                    }
                    regions.msix =
                        Some(Msix::read(capability, &mut read, &mut window).map_err(Error::Msix)?);
                }
                _ => {}
            }
        }
        regions.finish(device)
    }
}

#[derive(Default, Debug)]
struct Regions {
    common: Option<MemoryBarRange>,
    notify: Option<Notification>,
    isr: Option<MemoryBarRange>,
    device: Option<MemoryBarRange>,
    msix: Option<Msix>,
}

impl Regions {
    fn add(
        &mut self,
        device: Device,
        capability: Capability,
        mut read: impl FnMut(u16) -> Option<u32>,
        mut window: impl FnMut(u8) -> Option<Window>,
    ) -> Result<(), Error> {
        let [_, _, capability_bytes, kind] = capability.header().to_le_bytes();
        let Some(kind) = Region::from_type(kind) else {
            return Ok(());
        };
        let minimum = if kind == Region::Notify {
            NOTIFY_CAPABILITY_BYTES
        } else {
            REGION_CAPABILITY_BYTES
        };
        let bytes = u16::from(capability_bytes);
        if bytes < minimum || !capability.fits(bytes) {
            return Err(Error::InvalidCapability(kind));
        }
        let bar = capability.read_word(4, &mut read)? as u8;
        let offset = capability.read_word(8, &mut read)?;
        let length = capability.read_word(12, &mut read)?;
        let (alignment, minimum) = kind.extent(device);
        let range =
            window(bar).and_then(|window| MemoryBarRange::checked(bar, offset, length, window));
        let Some(range) = range.filter(|_| offset.is_multiple_of(alignment) && length >= minimum)
        else {
            return Ok(());
        };
        match kind {
            Region::Common => {
                self.common.get_or_insert(range);
            }
            Region::Notify => {
                let multiplier = capability.read_word(16, read)?;
                if multiplier == 0 || multiplier >= 2 && multiplier.is_power_of_two() {
                    self.notify.get_or_insert(Notification {
                        region: range,
                        multiplier,
                    });
                }
            }
            Region::Isr => {
                self.isr.get_or_insert(range);
            }
            Region::Device => {
                self.device.get_or_insert(range);
            }
        }
        Ok(())
    }

    fn finish(self, device: Device) -> Result<Transport, Error> {
        let common = self.common.ok_or(Error::MissingRegion(Region::Common))?;
        let notify = self.notify.ok_or(Error::MissingRegion(Region::Notify))?;
        let isr = self.isr.ok_or(Error::MissingRegion(Region::Isr))?;
        if matches!(device, Device::Block) && self.device.is_none() {
            return Err(Error::MissingRegion(Region::Device));
        }
        let regions = [Some(common), Some(notify.region), Some(isr), self.device];
        for (index, region) in regions.iter().enumerate() {
            let Some(region) = *region else { continue };
            if self.msix.is_some_and(|msix| msix.overlaps(region))
                || regions
                    .iter()
                    .skip(index + 1)
                    .flatten()
                    .any(|other| region.overlaps(*other))
            {
                return Err(Error::Overlap);
            }
        }
        Ok(Transport {
            common,
            notify,
            isr,
            device: self.device,
            msix: self.msix,
        })
    }
}
