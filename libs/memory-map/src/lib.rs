#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use core::fmt;

const PAGE_SIZE: u64 = 4096;

const MAX_REGIONS: usize = 128;

pub const CRASH_LOG_BYTES: u64 = 4 * PAGE_SIZE;
const CRASH_LOG_LIMIT: u64 = 1 << 32;
const CRASH_LOG_LEAST_RUN: u64 = 16 << 20;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemoryKind {
    Usable,
    BootloaderReclaimable,
    KernelAndModules,
    Framebuffer,
    AcpiReclaimable,
    AcpiNvs,
    Reserved,
    BadMemory,
    // The kernel's own claim on usable memory; no bootloader reports it.
    CrashLog,
    Other(u64),
}

impl MemoryKind {
    // Reclaimable kinds still have users.
    const fn is_allocatable(self) -> bool {
        matches!(self, Self::Usable)
    }

    pub const fn is_firmware_table(self) -> bool {
        matches!(self, Self::AcpiReclaimable | Self::AcpiNvs)
    }

    // Reserved ranges may be device holes.
    const fn is_direct_mapped(self) -> bool {
        matches!(
            self,
            Self::Usable
                | Self::BootloaderReclaimable
                | Self::KernelAndModules
                | Self::Framebuffer
                | Self::AcpiReclaimable
                | Self::AcpiNvs
                | Self::CrashLog
        )
    }

    const fn permits_device_mapping(self) -> bool {
        matches!(self, Self::Reserved | Self::Other(_))
    }

    // Handed out by the byte, so the direct map reaches the whole pages these bytes sit in.
    const fn is_byte_granular(self) -> bool {
        matches!(
            self,
            Self::Framebuffer | Self::AcpiReclaimable | Self::AcpiNvs
        )
    }
}

impl fmt::Display for MemoryKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Usable => formatter.write_str("usable"),
            Self::BootloaderReclaimable => formatter.write_str("bootloader reclaimable"),
            Self::KernelAndModules => formatter.write_str("kernel and modules"),
            Self::Framebuffer => formatter.write_str("framebuffer"),
            Self::AcpiReclaimable => formatter.write_str("acpi reclaimable"),
            Self::AcpiNvs => formatter.write_str("acpi nvs"),
            Self::Reserved => formatter.write_str("reserved"),
            Self::BadMemory => formatter.write_str("bad memory"),
            Self::CrashLog => formatter.write_str("crash log"),
            Self::Other(value) => write!(formatter, "unknown type {value}"),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MemoryRegion {
    pub base: u64,
    pub len: u64,
    pub kind: MemoryKind,
}

impl MemoryRegion {
    const fn end(self) -> u64 {
        self.base + self.len
    }

    const fn extent(self, coverage: Coverage) -> (u64, u64) {
        let end = self.end();
        if matches!(coverage, Coverage::Bytes) || self.len == 0 || !self.kind.is_byte_granular() {
            return (self.base, end);
        }
        match end.checked_next_multiple_of(PAGE_SIZE) {
            Some(page_end) => (self.base - self.base % PAGE_SIZE, page_end),
            None => (self.base, end),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Coverage {
    Bytes,
    Pages,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemoryMapError {
    Empty,
    TooMany { observed: usize, capacity: usize },
    InvalidRegion { base: u64, len: u64 },
    PageEndOverflow { base: u64, len: u64 },
}

impl fmt::Display for MemoryMapError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match *self {
            Self::Empty => formatter.write_str("the map is empty"),
            Self::TooMany { observed, capacity } => {
                write!(
                    formatter,
                    "the map has at least {observed} regions but storage holds {capacity}"
                )
            }
            Self::InvalidRegion { base, len } => {
                write!(formatter, "memory region {base:#x} + {len:#x} overflows")
            }
            Self::PageEndOverflow { base, len } => write!(
                formatter,
                "direct-mapped region {base:#x} + {len:#x} cannot cover its final page"
            ),
        }
    }
}

impl core::error::Error for MemoryMapError {}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct MemoryMap {
    regions: [MemoryRegion; MAX_REGIONS],
    count: usize,
}

impl MemoryMap {
    pub fn try_from_regions(
        regions: impl IntoIterator<Item = MemoryRegion>,
    ) -> Result<Self, MemoryMapError> {
        let mut stored = [MemoryRegion {
            base: 0,
            len: 0,
            kind: MemoryKind::Reserved,
        }; MAX_REGIONS];
        let mut count = 0usize;
        for region in regions {
            if count == MAX_REGIONS {
                return Err(MemoryMapError::TooMany {
                    observed: MAX_REGIONS + 1,
                    capacity: MAX_REGIONS,
                });
            }
            let Some(end) = region.base.checked_add(region.len) else {
                return Err(MemoryMapError::InvalidRegion {
                    base: region.base,
                    len: region.len,
                });
            };
            if region.len != 0
                && region.kind.is_direct_mapped()
                && end.checked_next_multiple_of(PAGE_SIZE).is_none()
            {
                return Err(MemoryMapError::PageEndOverflow {
                    base: region.base,
                    len: region.len,
                });
            }
            stored[count] = region;
            count += 1;
        }
        if count == 0 {
            return Err(MemoryMapError::Empty);
        }
        Ok(Self {
            regions: stored,
            count,
        })
    }

    // A full map or no large enough run leaves the machine without a crash log.
    #[must_use]
    pub fn with_crash_log(mut self) -> Self {
        if let Some(base) = self.crash_log_site()
            && let Some(slot) = self.regions.get_mut(self.count)
        {
            *slot = MemoryRegion {
                base,
                len: CRASH_LOG_BYTES,
                kind: MemoryKind::CrashLog,
            };
            self.count += 1;
        }
        self
    }

    pub fn crash_log(&self) -> Option<u64> {
        self.regions()
            .find(|region| region.kind == MemoryKind::CrashLog)
            .map(|region| region.base)
    }

    // The most aligned address in the middle half of the largest run: the next boot's map may
    // move the ends of a run by a few pages, which almost never moves this address.
    fn crash_log_site(&self) -> Option<u64> {
        let (base, end) = self
            .allocatable_runs()
            .map(|run| (run.base(), (run.base() + run.bytes()).min(CRASH_LOG_LIMIT)))
            .filter(|(base, end)| end.saturating_sub(*base) >= CRASH_LOG_LEAST_RUN)
            .max_by_key(|(base, end)| end - base)?;
        let quarter = (end - base) / 4;
        let below = base + quarter - 1;
        let last = end - quarter - CRASH_LOG_BYTES;
        let alignment = 1 << (below ^ last).ilog2();
        Some(last - last % alignment)
    }

    pub fn regions(&self) -> impl Iterator<Item = MemoryRegion> + '_ {
        self.regions[..self.count].iter().copied()
    }

    pub fn page_runs(&self) -> PageRuns<'_> {
        PageRuns {
            map: self,
            cursor: self.first_boundary(),
            done: false,
        }
    }

    pub fn allocatable_runs(&self) -> AllocatableRuns<'_> {
        AllocatableRuns {
            runs: self.page_runs(),
        }
    }

    pub fn covers(&self, start: u64, end: u64) -> bool {
        self.covered_by(start, end, |_| true, Coverage::Bytes)
    }

    fn covers_memory(&self, start: u64, end: u64) -> bool {
        self.covered_by(start, end, MemoryKind::is_direct_mapped, Coverage::Pages)
    }

    pub fn direct_map_cache(&self, start: u64, end: u64) -> Option<DirectMapCache> {
        if !self.covers_memory(start, end) {
            return None;
        }
        let touches_framebuffer = self.regions().any(|region| {
            let (base, limit) = region.extent(Coverage::Pages);
            region.len != 0 && region.kind == MemoryKind::Framebuffer && base < end && start < limit
        });
        if !touches_framebuffer {
            return Some(DirectMapCache::Normal);
        }
        self.covered_by(
            start,
            end,
            |kind| kind == MemoryKind::Framebuffer,
            Coverage::Pages,
        )
        .then_some(DirectMapCache::Framebuffer)
    }

    pub fn allows_device_mapping(&self, start: u64, end: u64) -> bool {
        start < end
            && self.regions().all(|region| {
                let overlaps = region.len != 0 && start < region.end() && region.base < end;
                !overlaps || region.kind.permits_device_mapping()
            })
    }

    // A long admitted span can jump a nested claim, so intersecting regions are arbitrated first.
    fn covered_by(
        &self,
        start: u64,
        end: u64,
        allowed: impl Fn(MemoryKind) -> bool,
        coverage: Coverage,
    ) -> bool {
        if start > end {
            return false;
        }
        if start < end
            && self.regions().any(|region| {
                region.len != 0
                    && region.base < end
                    && start < region.end()
                    && !allowed(region.kind)
            })
        {
            return false;
        }

        let mut cursor = start;
        for _ in 0..=self.count {
            if cursor >= end {
                return true;
            }
            let Some(reach) = self
                .regions()
                .map(|region| region.extent(coverage))
                .filter(|&(base, end)| base <= cursor && cursor < end)
                .map(|(_, end)| end)
                .max()
            else {
                return false;
            };
            if reach <= cursor {
                return false;
            }
            cursor = reach;
        }
        false
    }

    fn page_policy(&self, start: u64, end: u64) -> Option<(DirectMapCache, bool)> {
        if !self.covers_memory(start, end) {
            return None;
        }
        let mut framebuffer = false;
        for region in self.regions() {
            if region.len == 0 || start >= region.end() || region.base >= end {
                continue;
            }
            framebuffer |= region.kind == MemoryKind::Framebuffer;
        }
        let cache = if framebuffer {
            DirectMapCache::Framebuffer
        } else {
            DirectMapCache::Normal
        };
        Some((
            cache,
            self.covered_by(start, end, MemoryKind::is_allocatable, Coverage::Bytes),
        ))
    }

    fn first_boundary(&self) -> Option<u64> {
        self.boundary(None)
    }

    fn boundary_after(&self, after: u64) -> Option<u64> {
        self.boundary(Some(after))
    }

    fn boundary(&self, after: Option<u64>) -> Option<u64> {
        let mut found = None;
        for region in self.regions() {
            let end = region.end();
            let candidates = [
                Some(region.base - region.base % PAGE_SIZE),
                region.base.checked_next_multiple_of(PAGE_SIZE),
                Some(end - end % PAGE_SIZE),
                end.checked_next_multiple_of(PAGE_SIZE),
            ];
            for candidate in candidates.into_iter().flatten() {
                if after.is_some_and(|known| candidate <= known)
                    || found.is_some_and(|known| candidate >= known)
                {
                    continue;
                }
                found = Some(candidate);
            }
        }
        found
    }
}

impl fmt::Debug for MemoryMap {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MemoryMap")
            .field("regions", &self.count)
            .finish()
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DirectMapCache {
    Normal,
    Framebuffer,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PageRun {
    base: u64,
    bytes: u64,
    cache: DirectMapCache,
    allocatable: bool,
}

impl PageRun {
    pub const fn base(self) -> u64 {
        self.base
    }

    pub const fn bytes(self) -> u64 {
        self.bytes
    }

    pub const fn cache(self) -> DirectMapCache {
        self.cache
    }

    pub const fn is_allocatable(self) -> bool {
        self.allocatable
    }
}

#[derive(Debug)]
pub struct PageRuns<'map> {
    map: &'map MemoryMap,
    cursor: Option<u64>,
    done: bool,
}

impl Iterator for PageRuns<'_> {
    type Item = PageRun;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        let mut left = self.cursor?;
        loop {
            let Some(right) = self.map.boundary_after(left) else {
                self.done = true;
                return None;
            };
            let Some((cache, allocatable)) = self.map.page_policy(left, right) else {
                left = right;
                self.cursor = Some(left);
                continue;
            };

            let base = left;
            let mut end = right;
            loop {
                let Some(next) = self.map.boundary_after(end) else {
                    self.done = true;
                    break;
                };
                if self.map.page_policy(end, next) != Some((cache, allocatable)) {
                    self.cursor = Some(end);
                    break;
                }
                end = next;
            }
            return Some(PageRun {
                base,
                bytes: end - base,
                cache,
                allocatable,
            });
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AllocatableRun {
    base: u64,
    bytes: u64,
}

impl AllocatableRun {
    pub const fn base(self) -> u64 {
        self.base
    }

    pub const fn bytes(self) -> u64 {
        self.bytes
    }
}

#[derive(Debug)]
pub struct AllocatableRuns<'map> {
    runs: PageRuns<'map>,
}

impl Iterator for AllocatableRuns<'_> {
    type Item = AllocatableRun;

    fn next(&mut self) -> Option<Self::Item> {
        let run = self.runs.find(|run| run.is_allocatable())?;
        Some(AllocatableRun {
            base: run.base(),
            bytes: run.bytes(),
        })
    }
}

#[cfg(test)]
mod tests;
