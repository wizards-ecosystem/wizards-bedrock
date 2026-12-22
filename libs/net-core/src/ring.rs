use core::fmt;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ByteRing {
    start: usize,
    length: usize,
    capacity: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Storage,
    Overrun,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage => formatter.write_str("ring storage is not as long as the ring"),
            Self::Overrun => formatter.write_str("byte count past the end of the ring"),
        }
    }
}

impl core::error::Error for Error {}

impl ByteRing {
    pub const fn new(capacity: usize) -> Self {
        Self {
            start: 0,
            length: 0,
            capacity,
        }
    }

    pub const fn capacity(&self) -> usize {
        self.capacity
    }

    pub const fn length(&self) -> usize {
        self.length
    }

    pub const fn free(&self) -> usize {
        self.capacity - self.length
    }

    pub fn append(&mut self, storage: &mut [u8], data: &[u8]) -> Result<usize, Error> {
        let count = self.write(storage, 0, data)?;
        self.length += count;
        Ok(count)
    }

    // The offset counts from the tail, which does not move.
    pub fn write(&self, storage: &mut [u8], offset: usize, data: &[u8]) -> Result<usize, Error> {
        if storage.len() != self.capacity {
            return Err(Error::Storage);
        }
        let offset = offset.min(self.free());
        let count = data.len().min(self.free() - offset);
        let (low, high) = storage.split_at_mut(self.position(self.length + offset));
        let (first, second) = data[..count].split_at(count.min(high.len()));
        high[..first.len()].copy_from_slice(first);
        low[..second.len()].copy_from_slice(second);
        Ok(count)
    }

    pub fn extend(&mut self, count: usize) -> Result<(), Error> {
        if count > self.free() {
            return Err(Error::Overrun);
        }
        self.length += count;
        Ok(())
    }

    // Up to `count` bytes from `offset` past the head, in two slices where they wrap.
    pub fn read<'a>(
        &self,
        storage: &'a [u8],
        offset: usize,
        count: usize,
    ) -> Result<[&'a [u8]; 2], Error> {
        if storage.len() != self.capacity {
            return Err(Error::Storage);
        }
        let offset = offset.min(self.length);
        let count = count.min(self.length - offset);
        let (low, high) = storage.split_at(self.position(offset));
        let first = &high[..count.min(high.len())];
        Ok([first, &low[..count - first.len()]])
    }

    pub fn consume(&mut self, count: usize) -> Result<(), Error> {
        if count > self.length {
            return Err(Error::Overrun);
        }
        self.start = self.position(count);
        self.length -= count;
        Ok(())
    }

    // Where the byte `offset` past the head lies, for an offset of at most the capacity.
    const fn position(&self, offset: usize) -> usize {
        let room = self.capacity - self.start;
        if offset < room {
            self.start + offset
        } else {
            offset - room
        }
    }
}
