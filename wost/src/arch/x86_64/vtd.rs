use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;
use core::sync::atomic::{Ordering, fence};

use pci_config::Address;
use register_bits::{u32_halves, usize_from_u64};
pub use vtd::RemappedMsi;
use vtd::{
    AddressWidth, Capability, ContextEntry, ExtendedCapability, FaultRecording, FaultStatus,
    InterruptEntry, InvalidationDescriptor, InvalidationQueueSlot, RootEntry, Version,
    compatibility_interrupts_enabled, enable_interrupt_remapping, enable_translation,
    fault_event_control, global_command, global_status, interrupt_remapping_enabled,
    interrupt_table_address, interrupt_table_pointer_set, invalidation_queue_address,
    root_table_pointer_set, second_level, set_interrupt_table_pointer, set_root_table_pointer,
    takeover_ready, translation_enabled,
};
use x86_apic::vector::InterruptVector;

use crate::arch::x86_64::paging::ReleasableDevice;
use crate::arch::x86_64::vmx::Guest;
use crate::mm::{DmaMappingOwner, DmaSegment, IommuTable, PublishedIommuTable, TableWalks};

const DOMAINS: usize = 8;
pub const INTERRUPTS_PER_DOMAIN: usize = 16;
const INTERRUPT_ENTRIES: usize = DOMAINS * INTERRUPTS_PER_DOMAIN;

const WAIT_NS: u64 = 1_000_000_000;

// Counts polls only while the clock cannot say how long a wait has run.
const POLL_LIMIT: u32 = 1_000_000;

const PAGE: u64 = 4096;

// The level whose entries each cover a gigabyte.
const GIGABYTE: u8 = 2;

const ENTRIES: usize = (PAGE / 8) as usize;

const ENTRY_BYTES: u64 = 16;

const INVALIDATION_COMPLETE: u32 = 1;

// Allocated whole, so mapping never allocates; each 2 MiB region costs a leaf.
const TABLE_LIMIT: usize = 24;
const TABLE_MASK: u32 = (1 << TABLE_LIMIT) - 1;

// A device's write from here up is a message, whatever its domain maps.
const MESSAGE_START: u64 = 0xfee0_0000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    InvalidRange,
    OutsideAddressWidth,
    Register(usize),
    RegistersOutsideWindow(u64),
    UnsupportedVersion { version: u32 },
    NoAddressWidth { capability: u64 },
    NoDmaDraining,
    NoInterruptRemapping,
    NoExtendedInterruptMode,
    OutOfTables,
    Misaligned,
    FirmwareFacilitiesActive { status: u32 },
    RootTableRefused,
    InterruptTableRefused,
    InterruptRemappingTimeout,
    FaultInterruptMaskRefused,
    InterruptBoundaryLost,
    InterruptAlreadyRouted,
    InterruptRouteCount,
    NoActiveDomain,
    DomainStillActive,
    MappingSetMismatch,
    MappingOverlap,
    InvalidationQueueRefused,
    InvalidationQueueUnavailable,
    InvalidationQueueFault { status: u32 },
    QueuedInvalidationEnableTimeout,
    QueuedInvalidationIncomplete,
    TranslationTimeout,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRange => {
                formatter.write_str("the DMA run is empty or wraps the address space")
            }
            Self::OutsideAddressWidth => {
                formatter.write_str("the DMA run extends beyond the unit's address width")
            }
            Self::Register(offset) => {
                write!(formatter, "the register window refused offset {offset:#x}")
            }
            Self::RegistersOutsideWindow(end) => {
                write!(formatter, "unit registers end at {end:#x}, past the window")
            }
            Self::UnsupportedVersion { version } => {
                let version = Version::from_bits(*version);
                write!(
                    formatter,
                    "VT-d version {}.{} is outside the supported range",
                    version.major(),
                    version.minor()
                )
            }
            Self::NoAddressWidth { capability } => {
                write!(
                    formatter,
                    "no modelled page-table depth in capability {capability:#x}"
                )
            }
            Self::NoDmaDraining => {
                formatter.write_str("the unit does not drain both DMA reads and writes")
            }
            Self::NoInterruptRemapping => {
                formatter.write_str("the unit lacks interrupt remapping or queued invalidation")
            }
            Self::NoExtendedInterruptMode => {
                formatter.write_str("the unit cannot remap interrupts in x2apic mode")
            }
            Self::OutOfTables => formatter.write_str("no frame for a remapping table"),
            Self::Misaligned => formatter.write_str("a remapping table is not page aligned"),
            Self::FirmwareFacilitiesActive { status } => write!(
                formatter,
                "firmware left a remapping facility active in status {status:#x}"
            ),
            Self::RootTableRefused => {
                formatter.write_str("the root-table pointer was not accepted")
            }
            Self::InterruptTableRefused => {
                formatter.write_str("the interrupt-table pointer was not accepted")
            }
            Self::InterruptRemappingTimeout => {
                formatter.write_str("interrupt remapping did not switch")
            }
            Self::FaultInterruptMaskRefused => {
                formatter.write_str("the VT-d fault-event interrupt did not remain masked")
            }
            Self::InterruptBoundaryLost => {
                formatter.write_str("the unit lost its default-deny interrupt boundary")
            }
            Self::InterruptAlreadyRouted => {
                formatter.write_str("the domain already owns an interrupt")
            }
            Self::InterruptRouteCount => formatter.write_str("invalid number of interrupt routes"),
            Self::NoActiveDomain => formatter.write_str("the unit has no active DMA domain"),
            Self::DomainStillActive => formatter.write_str("the prior DMA domain is still active"),
            Self::MappingSetMismatch => {
                formatter.write_str("the supplied segments do not cover the DMA domain's mappings")
            }
            Self::MappingOverlap => formatter.write_str("a DMA mapping would replace a live leaf"),
            Self::InvalidationQueueRefused => {
                formatter.write_str("the invalidation queue did not read back as configured")
            }
            Self::InvalidationQueueUnavailable => {
                formatter.write_str("queued invalidation is unavailable")
            }
            Self::InvalidationQueueFault { status } => {
                write!(
                    formatter,
                    "queued invalidation faulted with status {status:#x}"
                )
            }
            Self::QueuedInvalidationEnableTimeout => {
                formatter.write_str("queued invalidation did not enable")
            }
            Self::QueuedInvalidationIncomplete => {
                formatter.write_str("queued invalidation descriptors did not complete")
            }
            Self::TranslationTimeout => formatter.write_str("translation did not switch"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SegmentChangeError {
    Refused(Error),
    Retained(Error),
}

impl fmt::Display for SegmentChangeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => {
                write!(formatter, "DMA segment change refused cleanly: {reason}")
            }
            Self::Retained(reason) => {
                write!(
                    formatter,
                    "DMA segment retained after an uncertain change: {reason}"
                )
            }
        }
    }
}

impl core::error::Error for SegmentChangeError {}

impl core::error::Error for Error {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct UnitFacts {
    pub capability: u64,
    pub extended: u64,
    pub levels: u8,
}

#[derive(Debug)]
pub struct Vtd {
    registers: ReleasableDevice,
    clock: fn() -> Option<u64>,
    capability: Capability,
    extended: ExtendedCapability,
    width: AddressWidth,
    // GCMD fields are write-only, so every command is built from this shadow.
    global_command: u32,
    root: PublishedIommuTable,
    context: PublishedIommuTable,
    interrupts: PublishedIommuTable,
    invalidation_queue: PublishedIommuTable,
    invalidation_status: PublishedIommuTable,
    invalidation_tail: Cell<Option<InvalidationQueueSlot>>,
    tables: PublishedIommuTable,
    domains: [Option<ActiveDomain>; DOMAINS],
    buses: [Option<u8>; DOMAINS],
}

#[derive(Clone, Copy, Debug)]
struct ActiveDomain {
    function: Address,
    owner: DmaMappingOwner,
    tables: u32,
    mappings: usize,
    // The domain walks a guest's own nested tables.
    guest: bool,
    interrupts: Option<InterruptRoutes>,
}

#[derive(Clone, Copy, Debug)]
struct InterruptRoutes {
    vector: InterruptVector,
    destinations: [u32; INTERRUPTS_PER_DOMAIN],
    count: usize,
}

impl InterruptRoutes {
    fn entries(&self, function: Address) -> impl Iterator<Item = InterruptEntry> + '_ {
        let requester = u16::from(function.bus()) << 8 | u16::from(Vtd::device_function(function));
        self.destinations[..self.count]
            .iter()
            .map(move |&destination| {
                InterruptEntry::fixed_edge(self.vector.get(), destination, requester)
            })
    }
}
#[derive(Debug)]
pub struct DmaSpace<'unit> {
    unit: &'unit mut Vtd,
    slot: usize,
}

#[derive(Debug)]
#[must_use = "a DMA domain proof is required to admit bus mastering"]
pub struct DmaDomain<'unit> {
    function: Address,
    owner: DmaMappingOwner,
    _unit: PhantomData<&'unit Vtd>,
}

#[derive(Debug)]
#[must_use = "interrupt isolation proof is required to admit bus mastering"]
pub struct InterruptIsolation<'unit> {
    owner: DmaMappingOwner,
    _unit: PhantomData<&'unit Vtd>,
}

impl InterruptIsolation<'_> {
    pub(crate) fn covers(&self, domain: &DmaDomain<'_>) -> bool {
        self.owner == domain.owner
    }
}

impl DmaDomain<'_> {
    pub const fn function(&self) -> Address {
        self.function
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[must_use = "a retargeted VT-d owner must be installed or quarantined"]
pub enum Retargeting {
    Retargeted,
    Refused(Error),
    Retained(Error),
}

#[derive(Debug)]
#[must_use = "a post-transition VT-d owner must be installed or quarantined"]
pub enum Establishment {
    Established(Vtd),
    Refused {
        reason: Error,
        registers: ReleasableDevice,
    },
    Retained {
        reason: Error,
        isolation: Vtd,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Fault {
    pub source: u16,
    pub address: u64,
    pub write: bool,
}

#[derive(Debug)]
struct Plan {
    capability: Capability,
    extended: ExtendedCapability,
    width: AddressWidth,
}

const CONTEXT: InvalidationDescriptor = InvalidationDescriptor::global_context();
const IOTLB: InvalidationDescriptor = InvalidationDescriptor::global_iotlb();
const DRAIN_DMA: InvalidationDescriptor = InvalidationDescriptor::global_iotlb_with_drain();
const INVALIDATE_INTERRUPTS: InvalidationDescriptor =
    InvalidationDescriptor::global_interrupt_entry_cache();

impl Vtd {
    pub fn establish_deny_all(
        registers: ReleasableDevice,
        clock: fn() -> Option<u64>,
        window: u64,
    ) -> Establishment {
        let plan = match Plan::read(&registers, window) {
            Ok(plan) => plan,
            Err(reason) => return Establishment::Refused { reason, registers },
        };
        let walks = if plan.extended.page_walk_coherent() {
            TableWalks::Coherent
        } else {
            TableWalks::Uncached
        };
        let (
            Some(root),
            Some(context),
            Some(interrupts),
            Some(invalidation_queue),
            Some(invalidation_status),
            Some(tables),
        ) = (
            IommuTable::new(1, walks),
            IommuTable::new(DOMAINS, walks),
            IommuTable::new(1, walks),
            IommuTable::new(1, TableWalks::Coherent),
            IommuTable::new(1, TableWalks::Coherent),
            IommuTable::new(TABLE_LIMIT * DOMAINS, walks),
        )
        else {
            return Establishment::Refused {
                reason: Error::OutOfTables,
                registers,
            };
        };
        let mut unit = Self {
            registers,
            clock,
            capability: plan.capability,
            extended: plan.extended,
            width: plan.width,
            global_command: 0,
            root: PublishedIommuTable::new(root),
            context: PublishedIommuTable::new(context),
            interrupts: PublishedIommuTable::new(interrupts),
            invalidation_queue: PublishedIommuTable::new(invalidation_queue),
            invalidation_status: PublishedIommuTable::new(invalidation_status),
            invalidation_tail: Cell::new(None),
            tables: PublishedIommuTable::new(tables),
            domains: [None; DOMAINS],
            buses: [None; DOMAINS],
        };
        match unit.transition() {
            Ok(()) => Establishment::Established(unit),
            Err(reason) => Establishment::Retained {
                reason,
                isolation: unit,
            },
        }
    }

    // The drain after TE settles every request that entered before the boundary.
    fn transition(&mut self) -> Result<(), Error> {
        self.mask_fault_interrupt()?;
        self.set_root_table()?;
        self.enable_queued_invalidation()?;
        self.invalidate([CONTEXT, IOTLB])?;
        self.set_interrupt_table()?;
        self.invalidate([INVALIDATE_INTERRUPTS])?;
        self.enable_interrupt_remapping()?;
        self.enable_translation()?;
        self.invalidate([DRAIN_DMA])?;
        self.is_boundary_active()
            .then_some(())
            .ok_or(Error::InterruptBoundaryLost)
    }

    const fn device_function(function: Address) -> u8 {
        (function.device() << 3) | function.function()
    }

    fn table_address(&self, slot: usize, index: usize) -> u64 {
        self.tables.address().get() + (slot * TABLE_LIMIT + index) as u64 * PAGE
    }

    fn table_index(&self, slot: usize, entry: u64) -> Option<usize> {
        let offset = second_level::address(entry).checked_sub(self.table_address(slot, 0))?;
        let index = usize::try_from(offset / PAGE).ok()?;
        let domain = self.domains[slot]?;
        (offset % PAGE == 0
            && index != 0
            && index < TABLE_LIMIT
            && domain.tables & (1 << index) != 0)
            .then_some(index)
    }

    fn slot(&self, function: Address) -> Option<usize> {
        self.domains.iter().position(|entry| {
            entry.is_some_and(|domain| domain.function == function.function_base())
        })
    }

    pub fn space(&mut self, function: Address) -> Option<DmaSpace<'_>> {
        let slot = self.slot(function)?;
        Some(DmaSpace { unit: self, slot })
    }

    pub fn functions(&self) -> impl Iterator<Item = Address> + '_ {
        self.domains.iter().flatten().map(|domain| domain.function)
    }

    fn context_slot(&self, bus: u8) -> Option<usize> {
        self.buses.iter().position(|entry| *entry == Some(bus))
    }

    fn context_address(&self, slot: usize) -> u64 {
        self.context.address().get() + slot as u64 * PAGE
    }

    fn context_index(slot: usize, function: Address) -> usize {
        slot * ENTRIES / 2 + usize::from(Self::device_function(function))
    }

    pub fn facts(&self) -> UnitFacts {
        UnitFacts {
            capability: self.capability.bits(),
            extended: self.extended.bits(),
            levels: self.width.levels(),
        }
    }

    fn map_segments(
        &mut self,
        slot: usize,
        blocks: &mut [&mut [DmaSegment]],
        access: impl Fn(usize) -> DmaAccess,
    ) -> Result<(), SegmentChangeError> {
        self.verify_idle_queue()
            .map_err(SegmentChangeError::Refused)?;
        if self.active_mut(slot).guest {
            return Err(SegmentChangeError::Refused(Error::MappingOverlap));
        }
        let staged = blocks
            .iter_mut()
            .flat_map(|block| block.iter_mut())
            .enumerate()
            .try_for_each(|(index, segment)| {
                match access(index) {
                    DmaAccess::Read => self.stage_segment::<true, false>(slot, segment),
                    DmaAccess::Write => self.stage_segment::<false, true>(slot, segment),
                    DmaAccess::ReadWrite => self.stage_segment::<true, true>(slot, segment),
                }
                .map_err(|error| (index, error))
            });
        if let Err((index, error)) = staged {
            // The refused segment can already be mapped. Undo only our prefix.
            self.revoke_mapped(slot, blocks, index)
                .map_err(SegmentChangeError::Retained)?;
            return Err(error);
        }
        if let Err(reason) = self.invalidate([IOTLB]) {
            let count = blocks.iter().map(|block| block.len()).sum();
            let _ = self.revoke_mapped(slot, blocks, count);
            return Err(SegmentChangeError::Retained(reason));
        }
        Ok(())
    }

    // The unit ignores the memory type bits a nested entry carries, so it walks the guest's tables
    // from the gigabyte down. A failure after the loan leaves the domain to `park`.
    fn map_guest(&mut self, slot: usize, guest: &mut Guest) -> Result<(), SegmentChangeError> {
        self.verify_idle_queue()
            .map_err(SegmentChangeError::Refused)?;
        let memory = guest.memory_mut();
        let (capability, width) = (self.capability, self.width);
        let walks = if self.extended.page_walk_coherent() {
            TableWalks::Coherent
        } else {
            TableWalks::Uncached
        };
        let domain = self.active_mut(slot);
        if domain.mappings != 0 || domain.guest {
            return Err(SegmentChangeError::Refused(Error::MappingOverlap));
        }
        if memory.bytes() > MESSAGE_START || !width.covers_on(capability, memory.bytes() - 1) {
            return Err(SegmentChangeError::Refused(Error::OutsideAddressWidth));
        }
        if !memory.lend(domain.owner, walks) {
            return Err(SegmentChangeError::Refused(Error::InvalidRange));
        }
        domain.guest = true;
        for (at, table) in memory.gigabytes() {
            let parent = self
                .table_for(slot, at, GIGABYTE + 1)
                .map_err(SegmentChangeError::Retained)?;
            let index = (slot * TABLE_LIMIT + parent) * ENTRIES
                + usize::from(self.width.index(at, GIGABYTE));
            if !self
                .tables
                .write_u64(index, second_level::table_pointer(table))
            {
                return Err(SegmentChangeError::Retained(Error::OutOfTables));
            }
        }
        self.invalidate([IOTLB])
            .map_err(SegmentChangeError::Retained)
    }

    fn stage_segment<const DEVICE_READS: bool, const DEVICE_WRITES: bool>(
        &mut self,
        slot: usize,
        segment: &mut DmaSegment,
    ) -> Result<(), SegmentChangeError> {
        let Some((physical, length)) = segment.address().zip(segment.len()) else {
            return Err(SegmentChangeError::Refused(Error::InvalidRange));
        };
        let domain = self.active_mut(slot);
        let owner = domain.owner;
        if !segment.begin_mapping(owner) {
            return Err(SegmentChangeError::Refused(Error::InvalidRange));
        }
        match self.map_range::<DEVICE_READS, DEVICE_WRITES>(slot, physical.get(), length) {
            Err(error @ SegmentChangeError::Retained(_)) => {
                segment.retain();
                self.active_mut(slot).mappings += 1;
                Err(error)
            }
            Err(error @ SegmentChangeError::Refused(_)) => {
                assert!(
                    segment.release_mapping(owner),
                    "mapping owner changed during rollback"
                );
                Err(error)
            }
            Ok(()) => {
                self.active_mut(slot).mappings += 1;
                Ok(())
            }
        }
    }

    fn active_mut(&mut self, slot: usize) -> &mut ActiveDomain {
        self.domains[slot]
            .as_mut()
            .unwrap_or_else(|| panic!("a DMA space lost its exclusively borrowed domain"))
    }

    fn map_range<const DEVICE_READS: bool, const DEVICE_WRITES: bool>(
        &mut self,
        slot: usize,
        physical: u64,
        length: u64,
    ) -> Result<(), SegmentChangeError> {
        let Some(last) = length
            .checked_sub(1)
            .and_then(|last| physical.checked_add(last))
        else {
            return Err(SegmentChangeError::Refused(Error::InvalidRange));
        };
        if !self.width.covers_on(self.capability, last) {
            return Err(SegmentChangeError::Refused(Error::OutsideAddressWidth));
        }
        let start = physical & !(PAGE - 1);
        let mut page = start;
        while page <= last {
            if let Err(reason) = self.map_page::<DEVICE_READS, DEVICE_WRITES>(slot, page) {
                let cleared = if page == start {
                    Ok(())
                } else {
                    self.clear_range(slot, start, page - PAGE)
                };
                return match self.finish_revocation(slot, cleared) {
                    Ok(()) => Err(SegmentChangeError::Refused(reason)),
                    Err(rollback) => Err(SegmentChangeError::Retained(rollback)),
                };
            }
            page += PAGE;
        }
        Ok(())
    }

    fn revoke_mapped(
        &mut self,
        slot: usize,
        blocks: &mut [&mut [DmaSegment]],
        count: usize,
    ) -> Result<(), Error> {
        if count == 0 {
            return Ok(());
        }
        let mut cleared = Ok(());
        for segment in blocks.iter().flat_map(|block| block.iter()).take(count) {
            cleared = cleared.and(self.clear_segment(slot, segment));
        }
        if let Err(reason) = self.finish_revocation(slot, cleared) {
            for segment in blocks
                .iter_mut()
                .flat_map(|block| block.iter_mut())
                .take(count)
            {
                segment.retain();
            }
            return Err(reason);
        }
        let domain = self.active_mut(slot);
        for segment in blocks
            .iter_mut()
            .flat_map(|block| block.iter_mut())
            .take(count)
        {
            assert!(
                segment.release_mapping(domain.owner),
                "mapping owner changed during revocation"
            );
            domain.mappings -= 1;
        }
        Ok(())
    }

    fn clear_segment(&mut self, slot: usize, segment: &DmaSegment) -> Result<(), Error> {
        let physical = segment.address().ok_or(Error::InvalidRange)?.get();
        let last = segment
            .len()
            .and_then(|length| length.checked_sub(1))
            .and_then(|offset| physical.checked_add(offset))
            .ok_or(Error::InvalidRange)?;
        self.clear_range(slot, physical & !(PAGE - 1), last)
    }

    fn finish_revocation(&mut self, slot: usize, cleared: Result<(), Error>) -> Result<(), Error> {
        let mut retired = 0;
        let unlinked = self.unlink_empty_tables(slot, 0, self.width.levels() - 1, &mut retired);
        let drained = self.invalidate([DRAIN_DMA]);
        cleared.and(unlinked).and(drained)?;
        self.active_mut(slot).tables &= !retired;
        Ok(())
    }

    fn unlink_empty_tables(
        &mut self,
        domain: usize,
        table: usize,
        level: u8,
        retired: &mut u32,
    ) -> Result<bool, Error> {
        let first = (domain * TABLE_LIMIT + table) * ENTRIES;
        let mut empty = true;
        for slot in first..first + ENTRIES {
            let entry = self.tables.read_u64(slot).ok_or(Error::OutOfTables)?;
            if entry == second_level::NOT_PRESENT {
                continue;
            }
            if level == 0 {
                return Ok(false);
            }
            if !second_level::is_present(entry) {
                empty = false;
                continue;
            }
            let child = self.table_index(domain, entry).ok_or(Error::OutOfTables)?;
            if *retired & (1 << child) != 0 {
                return Err(Error::MappingSetMismatch);
            }
            if self.unlink_empty_tables(domain, child, level - 1, retired)? {
                if !self.tables.write_u64(slot, second_level::NOT_PRESENT) {
                    return Err(Error::OutOfTables);
                }
                *retired |= 1 << child;
            } else {
                empty = false;
            }
        }
        Ok(empty)
    }

    fn clear_range(&mut self, slot: usize, start: u64, last: u64) -> Result<(), Error> {
        let mut page = start;
        let mut failure = None;
        while page <= last {
            if let Err(reason) = self.unmap_page(slot, page) {
                failure.get_or_insert(reason);
            }
            page += PAGE;
        }
        failure.map_or(Ok(()), Err)
    }

    fn domain(&self, slot: usize) -> Option<DmaDomain<'_>> {
        self.invalidation_tail.get()?;
        let domain = self.domains[slot]?;
        let function = domain.function;
        let context = self.context_slot(function.bus())?;
        let status = read_u32(&self.registers, vtd::register::GLOBAL_STATUS).ok()?;
        if !translation_enabled(status) {
            return None;
        }
        let root = RootEntry {
            lo: self.root.read_u64(usize::from(function.bus()) * 2)?,
            hi: self.root.read_u64(usize::from(function.bus()) * 2 + 1)?,
        };
        if !root.is_present() || root.context_table_address() != self.context_address(context) {
            return None;
        }
        let index = Self::context_index(context, function) * 2;
        let entry = ContextEntry {
            lo: self.context.read_u64(index)?,
            hi: self.context.read_u64(index + 1)?,
        };
        let names_this_domain = entry.is_present()
            && entry.translation_type() == 0
            && entry.second_level_address() == self.table_address(slot, 0)
            && entry.address_width_encoding() == self.width.context_encoding()
            && entry.domain_id() == (slot + 1) as u16;
        names_this_domain.then_some(DmaDomain {
            function,
            owner: domain.owner,
            _unit: PhantomData,
        })
    }

    fn interrupt_isolation(&self, slot: usize) -> Option<InterruptIsolation<'_>> {
        let domain = self.domains[slot]?;
        self.is_boundary_active().then_some(InterruptIsolation {
            owner: domain.owner,
            _unit: PhantomData,
        })
    }

    #[must_use]
    pub fn is_boundary_active(&self) -> bool {
        if self.verify_idle_queue().is_err() {
            return false;
        }
        let Ok(pointer) = read_u64(&self.registers, vtd::register::ROOT_TABLE_ADDRESS) else {
            return false;
        };
        let Ok(status) = read_u32(&self.registers, vtd::register::GLOBAL_STATUS) else {
            return false;
        };
        let Ok(fault_control) = read_u32(&self.registers, vtd::register::FAULT_EVENT_CONTROL)
        else {
            return false;
        };
        if !translation_enabled(status)
            || !interrupt_remapping_enabled(status)
            || compatibility_interrupts_enabled(status)
            || !fault_event_control::masked(fault_control)
            || pointer != self.root.address().get()
        {
            return false;
        }
        let Some(expected) =
            interrupt_table_address(self.interrupts.address().get(), INTERRUPT_ENTRIES)
        else {
            return false;
        };
        let Ok(observed) = read_u64(
            &self.registers,
            vtd::register::INTERRUPT_REMAPPING_TABLE_ADDRESS,
        ) else {
            return false;
        };
        if observed != expected {
            return false;
        }
        self.domains.iter().enumerate().all(|(slot, domain)| {
            let routes = domain
                .as_ref()
                .and_then(|domain| Some(domain.interrupts.as_ref()?.entries(domain.function)));
            routes
                .into_iter()
                .flatten()
                .chain(core::iter::repeat(InterruptEntry::ABSENT))
                .take(INTERRUPTS_PER_DOMAIN)
                .enumerate()
                .all(|(route, entry)| {
                    let word = (slot * INTERRUPTS_PER_DOMAIN + route) * 2;
                    self.interrupts.read_u64(word) == Some(entry.lo)
                        && self.interrupts.read_u64(word + 1) == Some(entry.hi)
                })
        })
    }

    fn route_interrupts(
        &mut self,
        slot: usize,
        vector: InterruptVector,
        destinations: &[u32],
    ) -> Result<impl Iterator<Item = RemappedMsi> + use<>, Error> {
        if destinations.is_empty() || destinations.len() > INTERRUPTS_PER_DOMAIN {
            return Err(Error::InterruptRouteCount);
        }
        if !self.is_boundary_active() {
            return Err(Error::InterruptBoundaryLost);
        }
        let domain = self.active_mut(slot);
        if domain.interrupts.is_some() {
            return Err(Error::InterruptAlreadyRouted);
        }
        let function = domain.function;
        let mut routes = InterruptRoutes {
            vector,
            destinations: [0; INTERRUPTS_PER_DOMAIN],
            count: destinations.len(),
        };
        routes.destinations[..routes.count].copy_from_slice(destinations);
        domain.interrupts = Some(routes);
        let first = slot * INTERRUPTS_PER_DOMAIN;
        for (route, entry) in routes.entries(function).enumerate() {
            publish_entry(&mut self.interrupts, first + route, entry.lo, entry.hi)?;
        }
        self.invalidate([INVALIDATE_INTERRUPTS])?;
        self.is_boundary_active()
            .then_some((first as u16..(first + routes.count) as u16).map(RemappedMsi::new))
            .ok_or(Error::InterruptBoundaryLost)
    }

    // FRI is latched only when PPF rises, so the walk starts there and wraps until a clear record.
    pub fn drain_faults(&mut self, mut observe: impl FnMut(Fault)) -> usize {
        let Ok(bits) = read_u32(&self.registers, vtd::register::FAULT_STATUS) else {
            return 0;
        };
        let status = FaultStatus::from_bits(bits);
        let mut drained = 0;
        let registers = self.capability.number_of_fault_recording_registers();
        let mut index = u16::from(status.fault_record_index());
        if status.primary_pending() && index < registers {
            while drained < usize::from(registers) {
                let Some(fault) = self.take_fault(index) else {
                    break;
                };
                observe(fault);
                drained += 1;
                index = (index + 1) % registers;
            }
        }
        if status.overflow() {
            let _ = write_u32(
                &mut self.registers,
                vtd::register::FAULT_STATUS,
                FaultStatus::acknowledge_overflow(),
            );
        }
        drained
    }

    fn take_fault(&mut self, index: u16) -> Option<Fault> {
        let base = self.capability.fault_recording_offset_bytes() + u64::from(index) * ENTRY_BYTES;
        let record = FaultRecording {
            lo: read_u64(&self.registers, base).ok()?,
            hi: read_u64(&self.registers, base + 8).ok()?,
        };
        if !record.is_fault() {
            return None;
        }
        write_u64(&mut self.registers, base + 8, FaultRecording::clear().hi).ok()?;
        Some(Fault {
            source: record.source_id(),
            address: record.fault_address(),
            write: !record.is_read_request(),
        })
    }

    pub fn park(
        &mut self,
        function: Address,
        blocks: &mut [&mut [DmaSegment]],
        guest: Option<&mut Guest>,
    ) -> Result<(), Error> {
        if !self.is_boundary_active() {
            return Err(Error::InterruptBoundaryLost);
        }
        let slot = self.slot(function).ok_or(Error::NoActiveDomain)?;
        let domain = self.domains[slot].ok_or(Error::NoActiveDomain)?;
        let mut mapped = 0;
        for segment in blocks
            .iter()
            .flat_map(|block| block.iter())
            .filter(|segment| segment.has_mapping())
        {
            if !segment.is_mapped_by(domain.owner) {
                return Err(Error::MappingSetMismatch);
            }
            mapped += 1;
        }
        let lent = guest
            .map(Guest::memory_mut)
            .filter(|memory| memory.is_lent_to(domain.owner));
        if mapped != domain.mappings || lent.is_some() != domain.guest {
            return Err(Error::MappingSetMismatch);
        }
        if let Some(routes) = domain.interrupts {
            let first = slot * INTERRUPTS_PER_DOMAIN;
            for route in first..first + routes.count {
                clear_entry(&mut self.interrupts, route)?;
            }
        }
        let bus = function.bus();
        let context = self.context_slot(bus).ok_or(Error::NoActiveDomain)?;
        let shared = self
            .functions()
            .any(|other| other.bus() == bus && other != function.function_base());
        clear_entry(&mut self.context, Self::context_index(context, function))?;
        if !shared {
            clear_entry(&mut self.root, usize::from(bus))?;
        }
        // The final wait covers both the interrupt drain and the translation revocation.
        if domain.interrupts.is_some() {
            self.invalidate([INVALIDATE_INTERRUPTS, CONTEXT, DRAIN_DMA])?;
            self.active_mut(slot).interrupts = None;
        } else {
            self.invalidate([CONTEXT, DRAIN_DMA])?;
        }
        if !self.is_boundary_active() {
            return Err(Error::InterruptBoundaryLost);
        }
        for segment in blocks
            .iter_mut()
            .flat_map(|block| block.iter_mut())
            .filter(|segment| segment.has_mapping())
        {
            assert!(
                segment.release_mapping(domain.owner),
                "a retiring domain lost a checked mapping"
            );
        }
        if let Some(memory) = lent {
            memory.reclaim(domain.owner);
        }
        self.domains[slot] = None;
        if !shared {
            self.buses[context] = None;
        }
        Ok(())
    }

    pub fn retarget(&mut self, function: Address) -> Retargeting {
        let function = function.function_base();
        if !self.is_boundary_active() {
            return Retargeting::Retained(Error::InterruptBoundaryLost);
        }
        if self.slot(function).is_some() {
            return Retargeting::Refused(Error::DomainStillActive);
        }
        let Some(slot) = self.domains.iter().position(Option::is_none) else {
            return Retargeting::Refused(Error::OutOfTables);
        };
        let bus = function.bus();
        let existing = self.context_slot(bus);
        let Some(context) = existing.or_else(|| self.buses.iter().position(Option::is_none)) else {
            return Retargeting::Refused(Error::OutOfTables);
        };
        let Some(owner) = DmaMappingOwner::allocate() else {
            return Retargeting::Refused(Error::OutOfTables);
        };
        let Some(entry) =
            ContextEntry::try_present(self.table_address(slot, 0), self.width, (slot + 1) as u16)
        else {
            return Retargeting::Refused(Error::Misaligned);
        };
        let Some(root) = RootEntry::try_present(self.context_address(context)) else {
            return Retargeting::Refused(Error::Misaligned);
        };
        if !self.tables.clear_page(slot * TABLE_LIMIT) {
            return Retargeting::Refused(Error::OutOfTables);
        }
        self.domains[slot] = Some(ActiveDomain {
            function,
            owner,
            tables: 1,
            mappings: 0,
            guest: false,
            interrupts: None,
        });
        self.buses[context] = Some(bus);
        if let Err(reason) = publish_entry(
            &mut self.context,
            Self::context_index(context, function),
            entry.lo,
            entry.hi,
        ) {
            return Retargeting::Retained(reason);
        }
        if existing.is_none()
            && let Err(reason) = publish_entry(&mut self.root, usize::from(bus), root.lo, root.hi)
        {
            return Retargeting::Retained(reason);
        }
        if let Err(reason) = self.invalidate([CONTEXT, IOTLB]) {
            return Retargeting::Retained(reason);
        }
        if self.domain(slot).is_none() || self.interrupt_isolation(slot).is_none() {
            return Retargeting::Retained(Error::InterruptBoundaryLost);
        }
        Retargeting::Retargeted
    }

    fn map_page<const DEVICE_READS: bool, const DEVICE_WRITES: bool>(
        &mut self,
        domain: usize,
        page: u64,
    ) -> Result<(), Error> {
        let table = self.table_for(domain, page, 1)?;
        let slot =
            (domain * TABLE_LIMIT + table) * ENTRIES + usize::from(self.width.index(page, 0));
        if second_level::is_present(self.tables.read_u64(slot).ok_or(Error::OutOfTables)?) {
            return Err(Error::MappingOverlap);
        }
        if self
            .tables
            .write_u64(slot, second_level::pte(page, DEVICE_READS, DEVICE_WRITES))
        {
            Ok(())
        } else {
            Err(Error::OutOfTables)
        }
    }

    // The table below the entry for `page` at level `lowest`, with every missing one made.
    fn table_for(&mut self, domain: usize, page: u64, lowest: u8) -> Result<usize, Error> {
        let mut table = 0usize;
        let first = domain * TABLE_LIMIT;
        let top = self.width.levels() - 1;
        for level in (lowest..=top).rev() {
            let slot = (first + table) * ENTRIES + usize::from(self.width.index(page, level));
            let entry = self.tables.read_u64(slot).ok_or(Error::OutOfTables)?;
            table = if second_level::is_present(entry) {
                self.table_index(domain, entry).ok_or(Error::OutOfTables)?
            } else {
                let available = TABLE_MASK & !self.active_mut(domain).tables;
                if available == 0 {
                    return Err(Error::OutOfTables);
                }
                let child = available.trailing_zeros() as usize;
                if !self.tables.clear_page(first + child) {
                    return Err(Error::OutOfTables);
                }
                let pointer = second_level::table_pointer(self.table_address(domain, child));
                if !self.tables.write_u64(slot, pointer) {
                    return Err(Error::OutOfTables);
                }
                self.active_mut(domain).tables |= 1 << child;
                child
            };
        }
        Ok(table)
    }

    fn unmap_page(&mut self, domain: usize, page: u64) -> Result<(), Error> {
        let mut table = 0usize;
        let first = domain * TABLE_LIMIT;
        let top = self.width.levels() - 1;
        for level in (1..=top).rev() {
            let slot = (first + table) * ENTRIES + usize::from(self.width.index(page, level));
            let entry = self.tables.read_u64(slot).ok_or(Error::OutOfTables)?;
            if !second_level::is_present(entry) {
                return Ok(());
            }
            table = self.table_index(domain, entry).ok_or(Error::OutOfTables)?;
        }
        let slot = (first + table) * ENTRIES + usize::from(self.width.index(page, 0));
        if self.tables.write_u64(slot, second_level::NOT_PRESENT) {
            Ok(())
        } else {
            Err(Error::OutOfTables)
        }
    }

    fn set_root_table(&mut self) -> Result<(), Error> {
        write_u64(
            &mut self.registers,
            vtd::register::ROOT_TABLE_ADDRESS,
            self.root.address().get(),
        )?;
        let command = set_root_table_pointer(self.global_command);
        write_u32(&mut self.registers, vtd::register::GLOBAL_COMMAND, command)?;
        self.poll_status(root_table_pointer_set, Error::RootTableRefused)?;
        let pointer = read_u64(&self.registers, vtd::register::ROOT_TABLE_ADDRESS)?;
        if pointer == self.root.address().get() {
            Ok(())
        } else {
            Err(Error::RootTableRefused)
        }
    }

    fn set_interrupt_table(&mut self) -> Result<(), Error> {
        let pointer = interrupt_table_address(self.interrupts.address().get(), INTERRUPT_ENTRIES)
            .ok_or(Error::InterruptTableRefused)?;
        write_u64(
            &mut self.registers,
            vtd::register::INTERRUPT_REMAPPING_TABLE_ADDRESS,
            pointer,
        )?;
        let command = set_interrupt_table_pointer(self.global_command);
        write_u32(&mut self.registers, vtd::register::GLOBAL_COMMAND, command)?;
        self.poll_status(interrupt_table_pointer_set, Error::InterruptTableRefused)?;
        let observed = read_u64(
            &self.registers,
            vtd::register::INTERRUPT_REMAPPING_TABLE_ADDRESS,
        )?;
        if observed == pointer {
            Ok(())
        } else {
            Err(Error::InterruptTableRefused)
        }
    }

    fn enable_queued_invalidation(&mut self) -> Result<(), Error> {
        let queue = invalidation_queue_address(self.invalidation_queue.address().get())
            .ok_or(Error::Misaligned)?;
        write_u64(
            &mut self.registers,
            vtd::register::INVALIDATION_QUEUE_TAIL,
            0,
        )?;
        write_u64(
            &mut self.registers,
            vtd::register::INVALIDATION_QUEUE_ADDRESS,
            queue,
        )?;
        self.global_command |= global_command::QIE;
        write_u32(
            &mut self.registers,
            vtd::register::GLOBAL_COMMAND,
            self.global_command,
        )?;
        self.poll_status(
            |status| status & global_status::QIES != 0,
            Error::QueuedInvalidationEnableTimeout,
        )?;
        self.check_queue_at(InvalidationQueueSlot::FIRST)?;
        self.invalidation_tail
            .set(Some(InvalidationQueueSlot::FIRST));
        Ok(())
    }

    fn check_queue_status(&self) -> Result<(), Error> {
        let status = read_u32(&self.registers, vtd::register::FAULT_STATUS)?;
        if FaultStatus::from_bits(status).invalidation_error() {
            return Err(Error::InvalidationQueueFault { status });
        }
        let status = read_u32(&self.registers, vtd::register::GLOBAL_STATUS)?;
        if status & global_status::QIES == 0 {
            return Err(Error::InvalidationQueueUnavailable);
        }
        Ok(())
    }

    fn check_queue_at(&self, tail: InvalidationQueueSlot) -> Result<(), Error> {
        self.check_queue_status()?;
        let base = read_u64(&self.registers, vtd::register::INVALIDATION_QUEUE_ADDRESS)?;
        let head = read_u64(&self.registers, vtd::register::INVALIDATION_QUEUE_HEAD)?;
        let hardware_tail = read_u64(&self.registers, vtd::register::INVALIDATION_QUEUE_TAIL)?;
        if base != self.invalidation_queue.address().get()
            || head != tail.byte_offset()
            || hardware_tail != head
        {
            return Err(Error::InvalidationQueueRefused);
        }
        Ok(())
    }

    fn verify_idle_queue(&self) -> Result<(), Error> {
        let tail = self
            .invalidation_tail
            .get()
            .ok_or(Error::InvalidationQueueUnavailable)?;
        self.check_queue_at(tail)
            .inspect_err(|_| self.invalidation_tail.set(None))
    }

    fn invalidate<const N: usize>(
        &mut self,
        descriptors: [InvalidationDescriptor; N],
    ) -> Result<(), Error> {
        // Leave one slot for the wait and one vacant so the tail cannot equal the head.
        const {
            assert!(
                N > 0 && N < u8::MAX as usize,
                "invalid queued invalidation batch"
            );
        }

        let mut tail = self
            .invalidation_tail
            .take()
            .ok_or(Error::InvalidationQueueUnavailable)?;
        self.check_queue_at(tail)?;
        let wait = InvalidationDescriptor::wait_status(
            self.invalidation_status.address().get(),
            INVALIDATION_COMPLETE,
        )
        .ok_or(Error::Misaligned)?;
        if !self.invalidation_status.write_u64(0, 0) {
            return Err(Error::OutOfTables);
        }
        for descriptor in descriptors.into_iter().chain(core::iter::once(wait)) {
            let word = tail.word_index();
            if !self.invalidation_queue.write_u64(word, descriptor.lo)
                || !self.invalidation_queue.write_u64(word + 1, descriptor.hi)
            {
                return Err(Error::OutOfTables);
            }
            tail = tail.next();
        }
        fence(Ordering::SeqCst);
        write_u64(
            &mut self.registers,
            vtd::register::INVALIDATION_QUEUE_TAIL,
            tail.byte_offset(),
        )?;
        let completed = self.wait(|unit| {
            unit.check_queue_status()?;
            let status = unit
                .invalidation_status
                .read_u32_at(0)
                .ok_or(Error::OutOfTables)?;
            Ok(status == INVALIDATION_COMPLETE
                && read_u64(&unit.registers, vtd::register::INVALIDATION_QUEUE_HEAD)?
                    == tail.byte_offset())
        })?;
        if !completed {
            return Err(Error::QueuedInvalidationIncomplete);
        }
        fence(Ordering::Acquire);
        self.check_queue_at(tail)?;
        self.invalidation_tail.set(Some(tail));
        Ok(())
    }

    fn enable_interrupt_remapping(&mut self) -> Result<(), Error> {
        self.global_command = enable_interrupt_remapping(self.global_command);
        write_u32(
            &mut self.registers,
            vtd::register::GLOBAL_COMMAND,
            self.global_command,
        )?;
        self.poll_status(
            |status| {
                interrupt_remapping_enabled(status) && !compatibility_interrupts_enabled(status)
            },
            Error::InterruptRemappingTimeout,
        )
    }

    // The fault-event MSI bypasses interrupt remapping, so it stays masked.
    fn mask_fault_interrupt(&mut self) -> Result<(), Error> {
        let prior = read_u32(&self.registers, vtd::register::FAULT_EVENT_CONTROL)?;
        write_u32(
            &mut self.registers,
            vtd::register::FAULT_EVENT_CONTROL,
            prior | fault_event_control::MASK,
        )?;
        let observed = read_u32(&self.registers, vtd::register::FAULT_EVENT_CONTROL)?;
        if fault_event_control::masked(observed) {
            Ok(())
        } else {
            Err(Error::FaultInterruptMaskRefused)
        }
    }

    fn enable_translation(&mut self) -> Result<(), Error> {
        self.global_command = enable_translation(self.global_command);
        write_u32(
            &mut self.registers,
            vtd::register::GLOBAL_COMMAND,
            self.global_command,
        )?;
        self.poll_status(translation_enabled, Error::TranslationTimeout)
    }

    fn poll_status(&self, ready: impl Fn(u32) -> bool, timeout: Error) -> Result<(), Error> {
        let register = vtd::register::GLOBAL_STATUS;
        self.wait(|unit| Ok(ready(read_u32(&unit.registers, register)?)))?
            .then_some(())
            .ok_or(timeout)
    }

    fn wait(&self, mut done: impl FnMut(&Self) -> Result<bool, Error>) -> Result<bool, Error> {
        let deadline = (self.clock)().map(|now| now.saturating_add(WAIT_NS));
        let mut attempts = POLL_LIMIT;
        loop {
            if done(self)? {
                return Ok(true);
            }
            match (deadline, (self.clock)()) {
                (Some(deadline), Some(now)) if now >= deadline => return Ok(false),
                (Some(_), Some(_)) => {}
                _ if attempts == 0 => return Ok(false),
                _ => attempts -= 1,
            }
            core::hint::spin_loop();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DmaAccess {
    Read,
    Write,
    ReadWrite,
}

impl DmaSpace<'_> {
    #[must_use = "an unmapped segment cannot be reached by the device"]
    pub fn map_segment_for_device_read(
        &mut self,
        segment: &mut DmaSegment,
    ) -> Result<(), SegmentChangeError> {
        self.map_segments(core::slice::from_mut(segment), |_| DmaAccess::Read)
    }

    #[must_use = "an unmapped segment cannot be reached by the device"]
    pub fn map_segment_for_device_write(
        &mut self,
        segment: &mut DmaSegment,
    ) -> Result<(), SegmentChangeError> {
        self.map_segments(core::slice::from_mut(segment), |_| DmaAccess::Write)
    }

    #[must_use = "the device must wait for all queue mappings"]
    pub fn map_queue_blocks(
        &mut self,
        blocks: &mut [&mut [DmaSegment]],
    ) -> Result<(), SegmentChangeError> {
        if blocks.iter().all(|block| block.is_empty())
            || blocks.iter().any(|block| !block.len().is_multiple_of(2))
        {
            return Err(SegmentChangeError::Refused(Error::InvalidRange));
        }
        self.unit.map_segments(self.slot, blocks, |index| {
            if index.is_multiple_of(2) {
                DmaAccess::Read
            } else {
                DmaAccess::Write
            }
        })
    }

    #[must_use = "the device must wait for all segment mappings"]
    pub fn map_segments(
        &mut self,
        segments: &mut [DmaSegment],
        access: impl Fn(usize) -> DmaAccess,
    ) -> Result<(), SegmentChangeError> {
        self.unit.map_segments(self.slot, &mut [segments], access)
    }

    // Every page of the guest's RAM, each at its guest physical address.
    #[must_use = "the device reaches the guest only once every page is mapped"]
    pub fn map_guest(&mut self, guest: &mut Guest) -> Result<(), SegmentChangeError> {
        self.unit.map_guest(self.slot, guest)
    }

    #[must_use = "a still-mapped segment is still reachable by the device"]
    pub fn unmap_segment(&mut self, segment: &mut DmaSegment) -> Result<(), SegmentChangeError> {
        self.unmap_segments(core::slice::from_mut(segment))
    }

    #[must_use = "a still-mapped segment is still reachable by the device"]
    pub fn unmap_segments(
        &mut self,
        segments: &mut [DmaSegment],
    ) -> Result<(), SegmentChangeError> {
        let owner = self.unit.active_mut(self.slot).owner;
        if segments
            .iter()
            .any(|segment| !segment.is_mapped_by(owner) || segment.is_retained())
        {
            return Err(SegmentChangeError::Refused(Error::InvalidRange));
        }
        let count = segments.len();
        self.unit
            .revoke_mapped(self.slot, &mut [segments], count)
            .map_err(SegmentChangeError::Retained)
    }

    pub fn domain(&self) -> Option<DmaDomain<'_>> {
        self.unit.domain(self.slot)
    }

    pub fn interrupt_isolation(&self) -> Option<InterruptIsolation<'_>> {
        self.unit.interrupt_isolation(self.slot)
    }

    pub fn route_interrupts(
        &mut self,
        vector: InterruptVector,
        destinations: &[u32],
    ) -> Result<impl Iterator<Item = RemappedMsi> + use<>, Error> {
        self.unit.route_interrupts(self.slot, vector, destinations)
    }
}

impl Plan {
    fn read(registers: &ReleasableDevice, window: u64) -> Result<Self, Error> {
        let version = Version::from_bits(read_u32(registers, vtd::register::VERSION)?);
        if !matches!(version.major(), 1..=5) {
            return Err(Error::UnsupportedVersion {
                version: version.bits(),
            });
        }
        let capability = Capability::from_bits(read_u64(registers, vtd::register::CAPABILITY)?);
        let extended =
            ExtendedCapability::from_bits(read_u64(registers, vtd::register::EXTENDED_CAPABILITY)?);
        let width = AddressWidth::choose(capability).ok_or(Error::NoAddressWidth {
            capability: capability.bits(),
        })?;
        if !capability.dma_draining() {
            return Err(Error::NoDmaDraining);
        }

        if !extended.interrupt_remapping() || !extended.queued_invalidation() {
            return Err(Error::NoInterruptRemapping);
        }
        if !extended.extended_interrupt_mode() {
            return Err(Error::NoExtendedInterruptMode);
        }
        let end = (vtd::register::INTERRUPT_REMAPPING_TABLE_ADDRESS + 8).max(
            capability.fault_recording_offset_bytes()
                + u64::from(capability.number_of_fault_recording_registers()) * ENTRY_BYTES,
        );
        if end > window {
            return Err(Error::RegistersOutsideWindow(end));
        }
        let status = read_u32(registers, vtd::register::GLOBAL_STATUS)?;
        if !takeover_ready(status) {
            return Err(Error::FirmwareFacilitiesActive { status });
        }
        Ok(Self {
            capability,
            extended,
            width,
        })
    }
}

fn read_u64(registers: &ReleasableDevice, offset: u64) -> Result<u64, Error> {
    let low = read_u32(registers, offset)?;
    let high = read_u32(registers, offset + 4)?;
    Ok(u64::from(low) | (u64::from(high) << 32))
}

// Low half first, so a command bit in the high half fires last.
fn write_u64(registers: &mut ReleasableDevice, offset: u64, value: u64) -> Result<(), Error> {
    let (low, high) = u32_halves(value);
    write_u32(registers, offset, low)?;
    write_u32(registers, offset + 4, high)
}

fn read_u32(registers: &ReleasableDevice, offset: u64) -> Result<u32, Error> {
    let offset = usize_from_u64(offset);
    registers
        .read_u32(offset)
        .map_err(|_| Error::Register(offset))
}

fn write_u32(registers: &mut ReleasableDevice, offset: u64, value: u32) -> Result<(), Error> {
    let offset = usize_from_u64(offset);
    registers
        .write_u32(offset, value)
        .map_err(|_| Error::Register(offset))
}

fn publish_entry(
    table: &mut PublishedIommuTable,
    index: usize,
    low: u64,
    high: u64,
) -> Result<(), Error> {
    let index = index * 2;
    // The low word publishes the entry after the high word is visible.
    if table.write_u64(index + 1, high) && table.write_u64(index, low) {
        Ok(())
    } else {
        Err(Error::OutOfTables)
    }
}

fn clear_entry(table: &mut PublishedIommuTable, index: usize) -> Result<(), Error> {
    let index = index * 2;
    if table.write_u64(index, 0) && table.write_u64(index + 1, 0) {
        Ok(())
    } else {
        Err(Error::OutOfTables)
    }
}
