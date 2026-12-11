use crate::Address;

const BUS_BYTES: u64 = 1 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct EcamWindow {
    physical: u64,
    bytes: u64,
    first_bus: u8,
    last_bus: u8,
}

impl EcamWindow {
    pub fn new(bus_zero: u64, first_bus: u8, last_bus: u8) -> Option<Self> {
        if bus_zero == 0 || !bus_zero.is_multiple_of(BUS_BYTES) || first_bus > last_bus {
            return None;
        }
        let physical = bus_zero.checked_add(u64::from(first_bus) * BUS_BYTES)?;
        let bytes = (u64::from(last_bus) - u64::from(first_bus) + 1) * BUS_BYTES;
        physical.checked_add(bytes)?;
        Some(Self {
            physical,
            bytes,
            first_bus,
            last_bus,
        })
    }

    pub const fn physical(self) -> u64 {
        self.physical
    }

    pub const fn bytes(self) -> u64 {
        self.bytes
    }

    pub fn buses(self) -> core::ops::RangeInclusive<u8> {
        self.first_bus..=self.last_bus
    }

    pub fn overlaps(self, other: Self) -> bool {
        self.first_bus <= other.last_bus && other.first_bus <= self.last_bus
    }

    pub fn offset(self, address: Address) -> Option<usize> {
        let bus = address.bus();
        if !self.buses().contains(&bus) {
            return None;
        }
        Some(
            (usize::from(bus - self.first_bus) << 20)
                | (usize::from(address.device()) << 15)
                | (usize::from(address.function()) << 12)
                | usize::from(address.offset()),
        )
    }
}
