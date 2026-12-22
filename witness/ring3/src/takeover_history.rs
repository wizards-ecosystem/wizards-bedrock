use native_abi::replay::{HEADER_BYTES, Kind, Record};

pub(super) const BYTES: usize = 8 << 20;

// Bytes that cannot follow what is kept: they are no records, or there is no room.
pub(super) struct Misfit;

// The kept log: every byte of the world's one log from `start` to `end`. Positions count from the
// log's first byte, and `whole` is where the last whole record ends.
pub(super) struct History {
    bytes: &'static mut [u8; BYTES],
    start: u64,
    pub(super) whole: u64,
    pub(super) end: u64,
}

impl History {
    pub(super) const fn over(bytes: &'static mut [u8; BYTES]) -> Self {
        Self {
            bytes,
            start: 0,
            whole: 0,
            end: 0,
        }
    }

    pub(super) const fn reset(&mut self, position: u64) {
        self.start = position;
        self.whole = position;
        self.end = position;
    }

    pub(super) const fn room(&self) -> u64 {
        BYTES as u64 - (self.end - self.start)
    }

    pub(super) fn append(&mut self, bytes: &[u8]) -> Result<(), Misfit> {
        if bytes.len() as u64 > self.room() {
            return Err(Misfit);
        }
        let at = (self.end % BYTES as u64) as usize;
        let (straight, wrapped) = bytes.split_at(bytes.len().min(BYTES - at));
        self.bytes[at..][..straight.len()].copy_from_slice(straight);
        self.bytes[..wrapped.len()].copy_from_slice(wrapped);
        self.end += bytes.len() as u64;
        while let Some((_, end)) = self.record(self.whole)? {
            self.whole = end;
        }
        Ok(())
    }

    // The kind and the end of the record that starts at `position`, if all of it is here.
    fn record(&self, position: u64) -> Result<Option<(Kind, u64)>, Misfit> {
        let mut header = [0; HEADER_BYTES];
        if self.read(position, &mut header) < HEADER_BYTES {
            return Ok(None);
        }
        let (kind, length) = Record::head(&header).ok_or(Misfit)?;
        let end = position + length as u64;
        Ok((end <= self.end).then_some((kind, end)))
    }

    // The same of a record that `append` has already passed.
    pub(super) fn whole_record(&self, position: u64) -> Option<(Kind, u64)> {
        if position >= self.whole {
            return None;
        }
        self.record(position).ok().flatten()
    }

    // Answers how many bytes from `position` on are here and were read.
    pub(super) fn read(&self, position: u64, into: &mut [u8]) -> usize {
        if position < self.start || position >= self.end {
            return 0;
        }
        let count = into.len().min((self.end - position) as usize);
        let at = (position % BYTES as u64) as usize;
        let (straight, wrapped) = into[..count].split_at_mut(count.min(BYTES - at));
        straight.copy_from_slice(&self.bytes[at..][..straight.len()]);
        wrapped.copy_from_slice(&self.bytes[..wrapped.len()]);
        count
    }

    pub(super) fn drop_before(&mut self, position: u64) {
        self.start = self.start.max(position.min(self.whole));
    }

    // Forgets what follows the end of the whole record at `position`.
    pub(super) fn cut(&mut self, position: u64) {
        self.whole = self.whole.min(position).max(self.start);
        self.end = self.whole;
    }
}
