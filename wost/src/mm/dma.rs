use core::mem::ManuallyDrop;
use core::num::NonZeroU64;
use core::sync::atomic::{AtomicU64, Ordering};

use frame_space::FRAME_SIZE;

use super::PhysicalAddress;
use super::direct::DirectSpan;
use super::frame::{Segment, allocate_contiguous};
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
    pub const VACANT: Self = Self {
        segment: None,
        mapping_owner: None,
    };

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
            Some(Backing::Shared(_)) => Some(SharedAllocation::LEN),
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

    pub fn access(&mut self) -> Option<DmaView<'_>> {
        self.span().map(DmaView)
    }

    #[must_use = "a refused DMA-segment read copied no bytes"]
    pub fn read_at(&self, offset: usize, into: &mut [u8]) -> bool {
        self.span().is_some_and(|span| span.read_at(offset, into))
    }

    pub fn retain(&mut self) {
        match self.segment.take() {
            Some(Backing::Run(segment)) => core::mem::forget(segment),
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

#[derive(Debug)]
pub struct DmaView<'segment>(DirectSpan<'segment>);

impl DmaView<'_> {
    #[must_use = "a refused DMA write changed no bytes"]
    pub fn write_at(&mut self, offset: usize, bytes: &[u8]) -> bool {
        self.0.write_at(offset, bytes)
    }

    #[must_use = "a refused DMA read copied no bytes"]
    pub fn read_at(&self, offset: usize, into: &mut [u8]) -> bool {
        self.0.read_at(offset, into)
    }

    #[must_use = "a refused DMA write changed no bytes"]
    pub fn write_u16(&mut self, offset: usize, value: u16) -> bool {
        self.0.write_u16(offset, value)
    }

    pub fn read_u16(&self, offset: usize) -> Option<u16> {
        self.0.read_u16(offset)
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
        span.read_u64(index.checked_mul(size_of::<u64>())?)
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "the clear goes through the direct map into frames this borrow owns"
    )]
    fn clear_page(&mut self, page: usize) -> bool {
        const BYTES: usize = FRAME_SIZE as usize;
        let Some(start) = page.checked_mul(BYTES) else {
            return false;
        };
        let Some(span) = DirectSpan::from_segment(&self.frames) else {
            return false;
        };
        (0..BYTES)
            .step_by(size_of::<u64>())
            .all(|offset| span.write_u64(start + offset, 0))
            && (self.walks == TableWalks::Coherent || span.flush_range(start, BYTES))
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

    pub(crate) fn clear_page(&mut self, page: usize) -> bool {
        self.table.clear_page(page)
    }
}
