use core::ops::Range;

use crate::{Fault, GuestMemory};

pub const MAX_SEGMENTS: usize = 34;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Segment {
    pub address: u64,
    pub bytes: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct Buffers {
    segments: [Segment; MAX_SEGMENTS],
    count: usize,
    bytes: u32,
}

impl Buffers {
    pub(crate) const EMPTY: Self = Self {
        segments: [Segment {
            address: 0,
            bytes: 0,
        }; MAX_SEGMENTS],
        count: 0,
        bytes: 0,
    };

    pub fn bytes(&self) -> u32 {
        self.bytes
    }

    pub fn segments(&self) -> impl Iterator<Item = Segment> + '_ {
        self.segments
            .iter()
            .take(self.count)
            .copied()
            .filter(|segment| segment.bytes > 0)
    }

    pub fn read(
        &self,
        memory: &impl GuestMemory,
        offset: u32,
        into: &mut [u8],
    ) -> Result<(), Fault> {
        for (address, range) in self.spans(offset, into.len())? {
            memory.read(address, &mut into[range])?;
        }
        Ok(())
    }

    pub fn write(
        &self,
        memory: &mut impl GuestMemory,
        offset: u32,
        bytes: &[u8],
    ) -> Result<(), Fault> {
        for (address, range) in self.spans(offset, bytes.len())? {
            memory.write(address, &bytes[range])?;
        }
        Ok(())
    }

    fn spans(
        &self,
        offset: u32,
        bytes: usize,
    ) -> Result<impl Iterator<Item = (u64, Range<usize>)> + '_, Fault> {
        let end = u32::try_from(bytes)
            .ok()
            .and_then(|bytes| offset.checked_add(bytes))
            .filter(|&end| end <= self.bytes)
            .ok_or(Fault)?;
        let mut at = 0;
        Ok(self.segments().filter_map(move |segment| {
            let first = at;
            at += segment.bytes;
            let start = offset.max(first);
            let stop = end.min(at);
            (start < stop).then(|| {
                (
                    segment.address + u64::from(start - first),
                    (start - offset) as usize..(stop - offset) as usize,
                )
            })
        }))
    }

    // Refuses a segment whose end or whose running total would not fit its integer.
    pub(crate) fn push(&mut self, segment: Segment) -> Result<(), Fault> {
        segment
            .address
            .checked_add(u64::from(segment.bytes))
            .ok_or(Fault)?;
        let bytes = self.bytes.checked_add(segment.bytes).ok_or(Fault)?;
        *self.segments.get_mut(self.count).ok_or(Fault)? = segment;
        self.count += 1;
        self.bytes = bytes;
        Ok(())
    }

    pub(crate) fn skip(&mut self, bytes: u32) {
        let mut left = bytes.min(self.bytes);
        self.bytes -= left;
        for segment in self.segments.iter_mut().take(self.count) {
            let taken = left.min(segment.bytes);
            segment.address += u64::from(taken);
            segment.bytes -= taken;
            left -= taken;
        }
    }

    pub(crate) fn pop_last_byte(&mut self) -> Option<u64> {
        let last = self
            .segments
            .iter_mut()
            .take(self.count)
            .rfind(|segment| segment.bytes > 0)?;
        last.bytes -= 1;
        self.bytes -= 1;
        Some(last.address + u64::from(last.bytes))
    }
}
