use core::mem::ManuallyDrop;
use core::num::NonZeroU64;
use core::sync::atomic::{AtomicU64, Ordering};

use super::PhysicalAddress;
use super::direct::DirectSpan;
use super::frame::{Segment, allocate_contiguous};
use super::pool::{ArenaFrame, FrameKind};
use super::shared::SharedAllocation;

// A mapped or uncertain segment never returns its frames: the device may still write them.
#[derive(Debug)]
pub struct DmaSegment {
    segment: Option<Backing>,
    mapping_owner: Option<DmaMappingOwner>,
}

#[derive(Debug)]
enum Backing {
    Run(Segment),
    Arena(ArenaFrame),
    Shared(SharedAllocation),
}

#[repr(transparent)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct DmaMappingOwner(NonZeroU64);

impl DmaMappingOwner {
    pub(crate) fn allocate() -> Option<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let identity = NEXT
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()?;
        NonZeroU64::new(identity).map(Self)
    }
}

impl DmaSegment {
    // A device may read every byte, so the run is cleared of whatever the kernel left in it.
    #[must_use = "a refused conversion frees the run"]
    pub fn zeroed(mut segment: Segment) -> Option<Self> {
        if !segment.zero() {
            return None;
        }
        Some(Self {
            segment: Some(Backing::Run(segment)),
            mapping_owner: None,
        })
    }

    pub fn zeroed_arena(frame: ArenaFrame) -> Option<Self> {
        if frame.kind() != FrameKind::ArenaData {
            return None;
        }
        let mut segment = Self {
            segment: Some(Backing::Arena(frame)),
            mapping_owner: None,
        };
        segment.zero().then_some(segment)
    }

    pub(super) const fn shared(allocation: SharedAllocation) -> Self {
        Self {
            segment: Some(Backing::Shared(allocation)),
            mapping_owner: None,
        }
    }

    pub(crate) fn begin_mapping(&mut self, owner: DmaMappingOwner) -> bool {
        if self.segment.is_none() || self.mapping_owner.is_some() {
            return false;
        }
        self.mapping_owner = Some(owner);
        true
    }

    pub(crate) fn is_mapped_by(&self, owner: DmaMappingOwner) -> bool {
        self.mapping_owner == Some(owner)
    }

    pub(crate) fn release_mapping(&mut self, owner: DmaMappingOwner) -> bool {
        if !self.is_mapped_by(owner) {
            return false;
        }
        self.mapping_owner = None;
        true
    }

    pub fn address(&self) -> Option<PhysicalAddress> {
        match &self.segment {
            Some(Backing::Run(segment)) => Some(segment.address()),
            Some(Backing::Arena(frame)) => Some(frame.address()),
            Some(Backing::Shared(allocation)) => Some(allocation.address()),
            None => None,
        }
    }

    #[expect(
        clippy::len_without_is_empty,
        reason = "None means retained by a device, not an empty collection"
    )]
    pub const fn len(&self) -> Option<u64> {
        match &self.segment {
            Some(Backing::Run(segment)) => Some(segment.len()),
            Some(Backing::Arena(_) | Backing::Shared(_)) => Some(frame_space::FRAME_SIZE),
            None => None,
        }
    }

    pub const fn is_retained(&self) -> bool {
        self.segment.is_none()
    }

    pub const fn has_mapping(&self) -> bool {
        self.mapping_owner.is_some()
    }

    fn span(&self) -> Option<DirectSpan<'_>> {
        match self.segment.as_ref()? {
            Backing::Run(segment) => DirectSpan::from_segment(segment),
            Backing::Arena(frame) => Some(frame.span()),
            Backing::Shared(allocation) => DirectSpan::from_shared(allocation),
        }
    }

    #[must_use = "a refused DMA-segment fill changed no bytes"]
    pub fn fill(&mut self, byte: u8) -> bool {
        self.span().is_some_and(|span| span.fill(byte))
    }

    #[must_use = "a refused DMA-segment clear changed no bytes"]
    pub fn zero(&mut self) -> bool {
        self.fill(0)
    }

    #[must_use = "a refused DMA-segment write changed no bytes"]
    pub fn write_at(&mut self, offset: usize, bytes: &[u8]) -> bool {
        self.span().is_some_and(|span| span.write_at(offset, bytes))
    }

    #[must_use = "a refused DMA word write changed no bytes"]
    pub fn write_u16_at(&mut self, offset: usize, value: u16) -> bool {
        self.span()
            .is_some_and(|span| span.write_u16(offset, value))
    }

    pub fn read_u16_at(&self, offset: usize) -> Option<u16> {
        self.span()?.read_u16(offset)
    }

    #[must_use = "a refused DMA-segment read copied no bytes"]
    pub fn read_at(&self, offset: usize, into: &mut [u8]) -> bool {
        self.span().is_some_and(|span| span.read_at(offset, into))
    }

    pub fn retain(&mut self) {
        match self.segment.take() {
            Some(Backing::Run(segment)) => core::mem::forget(segment),
            Some(Backing::Arena(frame)) => frame.quarantine(),
            Some(Backing::Shared(allocation)) => allocation.quarantine(),
            None => {}
        }
    }
}

impl Drop for DmaSegment {
    fn drop(&mut self) {
        if self.mapping_owner.is_some() {
            self.retain();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum TableWalks {
    Coherent,
    Uncached,
}

// Never mapped into any device's translation, so no device reaches the tables over it.
#[derive(Debug)]
pub(crate) struct IommuTable {
    frames: Segment,
    walks: TableWalks,
}

impl IommuTable {
    pub(crate) fn new(frames: usize, walks: TableWalks) -> Option<Self> {
        let segment = allocate_contiguous(frames, 1)?;
        let table = Self {
            frames: segment,
            walks,
        };
        let published = match walks {
            TableWalks::Coherent => true,
            TableWalks::Uncached => {
                DirectSpan::from_segment(&table.frames).is_some_and(|span| span.flush_all())
            }
        };
        published.then_some(table)
    }

    pub(crate) const fn address(&self) -> PhysicalAddress {
        self.frames.address()
    }

    #[must_use = "a refused IOMMU-table write changed no bytes"]
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "the write goes through the direct map into frames this borrow owns"
    )]
    pub(crate) fn write_u64(&mut self, index: usize, value: u64) -> bool {
        let walks = self.walks;
        let Some(span) = DirectSpan::from_segment(&self.frames) else {
            return false;
        };
        let Some(offset) = index.checked_mul(size_of::<u64>()) else {
            return false;
        };
        if !span.write_u64(offset, value) {
            return false;
        }
        match walks {
            TableWalks::Coherent => true,
            TableWalks::Uncached => {
                let flushed = span.flush_line_at(offset);
                core::sync::atomic::fence(Ordering::SeqCst);
                flushed
            }
        }
    }

    pub(crate) fn read_u64(&self, index: usize) -> Option<u64> {
        let span = DirectSpan::from_segment(&self.frames)?;
        let mut bytes = [0u8; 8];
        span.read_at(index.checked_mul(8)?, &mut bytes)
            .then(|| u64::from_le_bytes(bytes))
    }
}

// A unit may have observed it, so its frames are never freed.
#[derive(Debug)]
pub(crate) struct PublishedIommuTable {
    table: ManuallyDrop<IommuTable>,
}

impl PublishedIommuTable {
    pub(crate) const fn new(table: IommuTable) -> Self {
        Self {
            table: ManuallyDrop::new(table),
        }
    }

    pub(crate) fn address(&self) -> PhysicalAddress {
        self.table.address()
    }

    pub(crate) fn write_u64(&mut self, index: usize, value: u64) -> bool {
        self.table.write_u64(index, value)
    }

    pub(crate) fn read_u64(&self, index: usize) -> Option<u64> {
        self.table.read_u64(index)
    }

    pub(crate) fn read_u32_at(&self, offset: usize) -> Option<u32> {
        DirectSpan::from_segment(&self.table.frames)?.read_u32(offset)
    }
}
