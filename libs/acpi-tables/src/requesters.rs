use core::fmt;

use crate::dmar::{DeviceScopeKind, DeviceScopes, DmarEntries, DmarStructure};
use crate::{AcpiError, Bdf, BusRange, Sdt};

const MAX_DRHD_UNITS: usize = 64;
const MAX_REQUESTER_SCOPES: usize = 16;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RoutingError {
    UnresolvedScope { unit: u64 },
    UnsupportedScope { unit: u64 },
    TooManyScopes { unit: u64 },
    MultipleDefaultUnits,
    Ungoverned(Bdf),
    Ambiguous(Bdf),
}

impl fmt::Display for RoutingError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::UnresolvedScope { unit } => {
                write!(formatter, "unit {unit:#x} has an unresolved PCI scope")
            }
            Self::UnsupportedScope { unit } => write!(
                formatter,
                "unit {unit:#x} has an unsupported requester scope"
            ),
            Self::TooManyScopes { unit } => write!(
                formatter,
                "unit {unit:#x} exceeds {MAX_REQUESTER_SCOPES} PCI scopes"
            ),
            Self::MultipleDefaultUnits => {
                formatter.write_str("the PCI segment has multiple default remapping units")
            }
            Self::Ungoverned(bdf) => write!(formatter, "no remapping unit governs {bdf:?}"),
            Self::Ambiguous(bdf) => write!(
                formatter,
                "multiple explicit remapping scopes cover {bdf:?}"
            ),
        }
    }
}

impl core::error::Error for RoutingError {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DmarError {
    Table(AcpiError),
    ReservedRegionInverted { base: u64, limit: u64 },
    DuplicateUnit { register_base: u64 },
    InvalidUnitBase { register_base: u64 },
    TooManyUnits { maximum: usize },
}

impl fmt::Display for DmarError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Table(reason) => write!(formatter, "dmar is unusable: {reason}"),
            Self::ReservedRegionInverted { base, limit } => write!(
                formatter,
                "dmar reserved region [{base:#x}, {limit:#x}] has its limit before its base"
            ),
            Self::DuplicateUnit { register_base } => write!(
                formatter,
                "dmar has two drhd units at register base {register_base:#x}"
            ),
            Self::InvalidUnitBase { register_base } => {
                write!(
                    formatter,
                    "dmar drhd register base {register_base:#x} is invalid"
                )
            }
            Self::TooManyUnits { maximum } => {
                write!(formatter, "dmar has more than {maximum} drhd units")
            }
        }
    }
}

impl core::error::Error for DmarError {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Dmar<'table> {
    body: &'table [u8],
}

impl<'table> Dmar<'table> {
    pub const fn interrupt_remapping(self) -> bool {
        self.body[Sdt::LEN + 1] & 1 != 0
    }

    pub const fn x2apic_opt_out(self) -> bool {
        self.body[Sdt::LEN + 1] & (1 << 1) != 0
    }

    pub fn new(table: &'table [u8]) -> Result<Self, DmarError> {
        let entries = DmarEntries::new(table).map_err(DmarError::Table)?;
        let dmar = Self { body: entries.body };

        let units = dmar.drhds().take(MAX_DRHD_UNITS + 1).count();
        if units > MAX_DRHD_UNITS {
            return Err(DmarError::TooManyUnits {
                maximum: MAX_DRHD_UNITS,
            });
        }

        for (index, structure) in dmar.entries().enumerate() {
            match structure {
                DmarStructure::Drhd { register_base, .. } => {
                    if register_base == 0 || !register_base.is_multiple_of(4096) {
                        return Err(DmarError::InvalidUnitBase { register_base });
                    }
                    let duplicate = dmar.entries().skip(index + 1).any(|later| {
                        matches!(
                            later,
                            DmarStructure::Drhd { register_base: other, .. }
                                if other == register_base
                        )
                    });
                    if duplicate {
                        return Err(DmarError::DuplicateUnit { register_base });
                    }
                }
                DmarStructure::Rmrr { base, limit } if base > limit => {
                    return Err(DmarError::ReservedRegionInverted { base, limit });
                }
                _ => {}
            }
        }

        Ok(dmar)
    }

    // Skips `DmarEntries::new`'s validation, which `Dmar::new` already ran once.
    fn entries(&self) -> DmarEntries<'table> {
        DmarEntries {
            body: self.body,
            offset: DmarEntries::HEADER,
        }
    }

    fn drhds(&self) -> impl Iterator<Item = Drhd<'table>> {
        self.entries().filter_map(|structure| match structure {
            DmarStructure::Drhd {
                include_pci_all,
                segment,
                register_base,
                scopes,
            } => Some(Drhd {
                include_pci_all,
                segment,
                register_base,
                scopes,
            }),
            _ => None,
        })
    }

    pub fn unit_count(&self) -> usize {
        self.drhds().count()
    }

    pub fn segment_is_covered(&self, segment: u16, attested_base: Option<u64>) -> bool {
        if self
            .entries()
            .any(|structure| matches!(structure, DmarStructure::Rmrr { .. }))
            || self.drhds().any(|unit| unit.segment != segment)
        {
            return false;
        }
        let mut units = self.drhds();
        let Some(first) = units.next() else {
            return false;
        };
        let count = self.drhds().filter(|unit| unit.include_pci_all).count();
        count == 1
            || (count == 0 && units.next().is_none() && attested_base == Some(first.register_base))
    }

    pub fn register_bases(&self) -> impl Iterator<Item = u64> + '_ {
        self.drhds().map(|unit| unit.register_base)
    }

    pub fn routing<F: Fn(Bdf) -> Option<BusRange>>(
        self,
        segment: u16,
        bridge: F,
    ) -> Result<RequesterRouting<'table, F>, RoutingError> {
        let mut default = None;
        for unit in self.drhds().filter(|unit| unit.segment == segment) {
            if unit.include_pci_all && default.replace(unit.register_base).is_some() {
                return Err(RoutingError::MultipleDefaultUnits);
            }
            let mut count = 0;
            for scope in DeviceScopes::new(unit.scopes) {
                match scope.kind() {
                    DeviceScopeKind::PciEndpoint | DeviceScopeKind::PciSubHierarchy => {
                        count += 1;
                        if count > MAX_REQUESTER_SCOPES {
                            return Err(RoutingError::TooManyScopes {
                                unit: unit.register_base,
                            });
                        }
                        if scope.walk(segment, &bridge).is_none() {
                            return Err(RoutingError::UnresolvedScope {
                                unit: unit.register_base,
                            });
                        }
                    }
                    DeviceScopeKind::IoApic | DeviceScopeKind::Hpet => {}
                    DeviceScopeKind::AcpiNamespaceDevice | DeviceScopeKind::Other => {
                        return Err(RoutingError::UnsupportedScope {
                            unit: unit.register_base,
                        });
                    }
                }
            }
        }
        Ok(RequesterRouting {
            dmar: self,
            segment,
            bridge,
            default,
        })
    }
}

#[derive(Debug)]
pub struct RequesterRouting<'table, F> {
    dmar: Dmar<'table>,
    segment: u16,
    bridge: F,
    default: Option<u64>,
}

impl<F: Fn(Bdf) -> Option<BusRange>> RequesterRouting<'_, F> {
    pub fn unit_for(
        &self,
        bdf: Bdf,
        hierarchy: impl Fn(Bdf, Bdf) -> bool,
    ) -> Result<u64, RoutingError> {
        if bdf.segment() != self.segment {
            return Err(RoutingError::Ungoverned(bdf));
        }
        let mut owner = None;
        for unit in self
            .dmar
            .drhds()
            .filter(|unit| unit.segment == self.segment)
        {
            let covers = DeviceScopes::new(unit.scopes).any(|scope| {
                scope
                    .walk(self.segment, &self.bridge)
                    .is_some_and(|named| named.covers(bdf, &hierarchy))
            });
            if covers && owner.replace(unit.register_base).is_some() {
                return Err(RoutingError::Ambiguous(bdf));
            }
        }
        owner.or(self.default).ok_or(RoutingError::Ungoverned(bdf))
    }
}

#[derive(Debug)]
struct Drhd<'table> {
    include_pci_all: bool,
    segment: u16,
    register_base: u64,
    scopes: &'table [u8],
}
