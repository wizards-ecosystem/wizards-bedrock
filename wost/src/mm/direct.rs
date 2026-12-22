use core::marker::PhantomData;
use core::sync::atomic::Ordering;

use mmio_range::AccessRange;

use super::frame::Segment;
use super::shared::SharedAllocation;
use super::{PhysicalAddress, direct_pointer};
use crate::arch::current::cpu;

// An array can lower to eight volatile byte loads. A buffer may start at any byte.
#[repr(C, packed)]
struct UnalignedWord(u64);

#[derive(Debug)]
pub(super) struct DirectSpan<'authority> {
    base: *mut u8,
    len: usize,
    _authority: PhantomData<&'authority ()>,
}

impl<'authority> DirectSpan<'authority> {
    pub(super) fn from_segment(segment: &'authority Segment) -> Option<Self> {
        // SAFETY: a live `Segment` is the allocator's unique handle for every
        // frame in this run and keeps those direct-mapped bytes allocated.
        unsafe { Self::from_proven_run(segment.address(), segment.len()) }
    }

    pub(super) fn from_shared(allocation: &'authority SharedAllocation) -> Option<Self> {
        // SAFETY: `SharedAllocation` retains its segment for this borrow and
        // permits byte access specifically through volatile operations.
        unsafe { Self::from_proven_run(allocation.address(), SharedAllocation::LEN) }
    }

    /// # Safety
    ///
    /// The `len` bytes at `physical` must stay allocated and direct-mapped for `'authority`.
    /// They must back no live Rust reference meanwhile, since the span writes them through `&self`.
    pub(super) unsafe fn from_proven_run(physical: PhysicalAddress, len: u64) -> Option<Self> {
        let len = usize::try_from(len).ok()?;
        let base = direct_pointer(physical, len as u64)?;
        Some(Self {
            base,
            len,
            _authority: PhantomData,
        })
    }

    #[cfg(feature = "selftest")]
    fn read_byte(&self, offset: usize) -> Option<u8> {
        if offset >= self.len {
            return None;
        }
        let source = self.base.wrapping_add(offset);
        // SAFETY: the span's authority keeps the run live, and the checked
        // offset names exactly one byte within it.
        Some(unsafe { source.read_volatile() })
    }

    pub(super) fn fill(&self, byte: u8) -> bool {
        let bytes = [byte; 8];
        let full = self.len / 8 * 8;
        (0..full)
            .step_by(8)
            .all(|offset| self.write_at(offset, &bytes))
            && self.write_at(full, &bytes[..self.len - full])
    }

    pub(super) fn copy_words_from(&self, source: &Self, range: core::ops::Range<usize>) -> bool {
        const WORD: usize = size_of::<UnalignedWord>();
        if range.start > range.end
            || range.end > self.len.min(source.len)
            || !range.start.is_multiple_of(WORD)
            || !range.end.is_multiple_of(WORD)
        {
            return false;
        }
        for at in range.step_by(WORD) {
            let from = source.base.wrapping_add(at).cast::<UnalignedWord>();
            let into = self.base.wrapping_add(at).cast::<UnalignedWord>();
            // SAFETY: the source span keeps this complete byte-aligned word live for the read.
            let word = unsafe { from.read_volatile() };
            // SAFETY: the same checked interval lies in the writable destination span.
            unsafe { into.write_volatile(word) };
        }
        true
    }

    pub(super) fn write_at(&self, offset: usize, bytes: &[u8]) -> bool {
        let Ok(range) = AccessRange::repeated(offset, bytes.len(), 1, self.len) else {
            return false;
        };
        let (words, tail) = bytes.as_chunks::<8>();
        let mut target = self.base.wrapping_add(range.offset());
        for word in words {
            let value = UnalignedWord(u64::from_ne_bytes(*word));
            // SAFETY: each byte-aligned word lies inside the checked live range.
            unsafe { target.cast::<UnalignedWord>().write_volatile(value) };
            target = target.wrapping_add(8);
        }
        for &byte in tail {
            // SAFETY: the tail lies inside the same checked live range.
            unsafe { target.write_volatile(byte) };
            target = target.wrapping_add(1);
        }
        true
    }

    pub(super) fn write_u16(&self, offset: usize, value: u16) -> bool {
        let Some(word) = self.word::<u16>(offset) else {
            return false;
        };
        // SAFETY: the span keeps this checked, aligned word live without Rust references.
        unsafe { word.write_volatile(value.to_le()) };
        true
    }

    pub(super) fn read_u16(&self, offset: usize) -> Option<u16> {
        let word = self.word::<u16>(offset)?;
        // SAFETY: the span keeps this checked, aligned word live without Rust references.
        let value = unsafe { word.read_volatile() };
        Some(u16::from_le(value))
    }

    pub(super) fn write_u64(&self, offset: usize, value: u64) -> bool {
        let Some(word) = self.word::<u64>(offset) else {
            return false;
        };
        // SAFETY: the span keeps this checked, aligned qword live without Rust references.
        unsafe { word.write_volatile(value.to_le()) };
        true
    }

    pub(super) fn read_u64(&self, offset: usize) -> Option<u64> {
        let word = self.word::<u64>(offset)?;
        // SAFETY: the span keeps this checked, aligned qword live without Rust references.
        let value = unsafe { word.read_volatile() };
        Some(u64::from_le(value))
    }

    pub(super) fn read_u32(&self, offset: usize) -> Option<u32> {
        let word = self.word::<u32>(offset)?;
        // SAFETY: the span keeps this checked, aligned dword live without Rust references.
        let value = unsafe { word.read_volatile() };
        Some(u32::from_le(value))
    }

    fn word<T>(&self, offset: usize) -> Option<*mut T> {
        let end = offset.checked_add(size_of::<T>())?;
        let pointer = self.base.wrapping_add(offset);
        if end > self.len || !(pointer as usize).is_multiple_of(align_of::<T>()) {
            return None;
        }
        Some(pointer.cast())
    }

    pub(super) fn read_at(&self, offset: usize, into: &mut [u8]) -> bool {
        let Ok(range) = AccessRange::repeated(offset, into.len(), 1, self.len) else {
            return false;
        };
        let (words, tail) = into.as_chunks_mut::<8>();
        let mut source = self.base.wrapping_add(range.offset());
        for word in words {
            // SAFETY: each byte-aligned word lies inside the checked live range.
            *word = unsafe { source.cast::<UnalignedWord>().read_volatile() }
                .0
                .to_ne_bytes();
            source = source.wrapping_add(8);
        }
        for byte in tail {
            // SAFETY: the tail lies inside the same checked live range.
            *byte = unsafe { source.read_volatile() };
            source = source.wrapping_add(1);
        }
        true
    }

    pub(super) fn flush_line_at(&self, offset: usize) -> bool {
        if offset >= self.len {
            return false;
        }
        let line = self.base.wrapping_add(offset);
        // SAFETY: the span's authority keeps the run live in the direct map, and
        // the checked offset names a byte within it, so the line is mapped.
        unsafe { cpu::flush_cache_line(line) };
        true
    }

    pub(super) fn flush_all(&self) -> bool {
        self.flush_range(0, self.len)
    }

    pub(super) fn flush_range(&self, start: usize, len: usize) -> bool {
        let Some(end) = start
            .checked_add(len)
            .filter(|end| *end <= self.len && start.is_multiple_of(CACHE_LINE))
        else {
            return false;
        };
        let flushed = (start..end)
            .step_by(CACHE_LINE)
            .all(|offset| self.flush_line_at(offset));
        core::sync::atomic::fence(Ordering::SeqCst);
        flushed
    }

    #[cfg(feature = "selftest")]
    pub(super) fn all_bytes_equal(&self, byte: u8) -> bool {
        let Ok(range) = AccessRange::repeated(0, self.len, 1, self.len) else {
            return false;
        };
        range
            .offsets()
            .all(|offset| self.read_byte(offset) == Some(byte))
    }
}

// The `clflush` line every x86-64 processor reports; a smaller line is still covered.
pub(super) const CACHE_LINE: usize = 64;
