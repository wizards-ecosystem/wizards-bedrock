use core::sync::atomic::{Ordering, fence};

use virtio_queue::{DESCRIPTOR_BYTES, HEADER_BYTES, MAX_FRAME, MIN_FRAME, USED_ELEMENT_BYTES};

use super::{
    AVAILABLE, BATCH, BUFFER_BYTES, DEPTH, Direction, Error, PAIRS, USED_EVENT, read_payload,
};
use crate::split::{self, Memory};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Received {
    Pending,
    Dropped,
    Frame(usize),
}

// One side of a pair whose buffers go to the device and come back one by one, in any order.
#[derive(Debug)]
pub struct Stream {
    direction: Direction,
    addresses: [[u64; 2]; PAIRS],
    // One bit for each buffer the device holds, and for each it will hold after `publish`.
    held: u32,
    offered: u32,
    available: u16,
    published: u16,
    used: u16,
    reported: u16,
}

impl Stream {
    pub const fn new(direction: Direction, addresses: [[u64; 2]; PAIRS]) -> Self {
        Self {
            direction,
            addresses,
            held: 0,
            offered: 0,
            available: 0,
            published: 0,
            used: 0,
            reported: 0,
        }
    }

    // Gives the device every free receive buffer.
    pub fn refill(&mut self, memory: &mut impl Memory) -> Result<(), Error> {
        if self.direction != Direction::Receive {
            return Err(Error::Queue);
        }
        while let Some(head) = self.free_head() {
            self.offer(memory, head, BUFFER_BYTES)?;
        }
        self.publish(memory)
    }

    pub fn receive(
        &mut self,
        memory: &impl Memory,
        frame: &mut [u8; MAX_FRAME],
    ) -> Result<Received, Error> {
        if self.direction != Direction::Receive {
            return Err(Error::Queue);
        }
        let Some((head, bytes)) = self.complete(memory)? else {
            return Ok(Received::Pending);
        };
        let length = bytes
            .checked_sub(HEADER_BYTES)
            .filter(|length| *length <= MAX_FRAME)
            .ok_or(Error::Completion)?;
        if length < MIN_FRAME {
            return Ok(Received::Dropped);
        }
        read_payload(memory, head, &mut frame[..length])?;
        Ok(Received::Frame(length))
    }

    // Takes back what the device has sent and answers how many more frames fit.
    pub fn room(&mut self, memory: &impl Memory) -> Result<usize, Error> {
        if self.direction != Direction::Transmit {
            return Err(Error::Queue);
        }
        while self.complete(memory)?.is_some() {}
        Ok((self.held | self.offered).count_zeros() as usize)
    }

    pub fn transmit(&mut self, memory: &mut impl Memory, frame: &[u8]) -> Result<(), Error> {
        if self.direction != Direction::Transmit || !(MIN_FRAME..=MAX_FRAME).contains(&frame.len())
        {
            return Err(Error::Queue);
        }
        let head = self.free_head().ok_or(Error::Queue)?;
        let (page, offset) = self.direction.buffer(head);
        if !memory.write(page, offset, &[0; HEADER_BYTES])
            || !memory.write(page, offset + HEADER_BYTES, frame)
        {
            return Err(Error::Memory);
        }
        self.offer(memory, head, HEADER_BYTES + frame.len())
    }

    // Shows the device what was offered. Its doorbell comes after.
    pub fn publish(&mut self, memory: &mut impl Memory) -> Result<(), Error> {
        fence(Ordering::Release);
        let index = AVAILABLE + split::RING_INDEX;
        if !memory.write_index(self.direction.ring(), index, self.available) {
            return Err(Error::Memory);
        }
        self.published = self.available;
        self.held |= self.offered;
        self.offered = 0;
        Ok(())
    }

    // Asks for an interrupt at the next completion; answers whether one has already happened.
    pub fn arm(&mut self, memory: &mut impl Memory) -> Result<bool, Error> {
        if !memory.write_index(self.direction.ring(), USED_EVENT, self.used) {
            return Err(Error::Memory);
        }
        // The device writes its index and then reads this request, so one side sees the other.
        fence(Ordering::SeqCst);
        let reported = memory
            .read_index(self.direction.ring() + 1)
            .ok_or(Error::Memory)?;
        Ok(reported != self.used)
    }

    fn free_head(&self) -> Option<usize> {
        let head = (self.held | self.offered).trailing_ones() as usize;
        (head < BATCH).then_some(head)
    }

    fn offer(&mut self, memory: &mut impl Memory, head: usize, bytes: usize) -> Result<(), Error> {
        let ring = self.direction.ring();
        let (page, offset) = self.direction.buffer(head);
        let descriptor = split::descriptor(
            self.addresses[page / 2][page % 2] + offset as u64,
            bytes as u32,
            self.direction == Direction::Receive,
            None,
        );
        let slot = usize::from(self.available % DEPTH);
        if !memory.write(ring, head * DESCRIPTOR_BYTES, &descriptor)
            || !memory.write_index(
                ring,
                AVAILABLE + split::RING_ELEMENTS + slot * size_of::<u16>(),
                head as u16,
            )
        {
            return Err(Error::Memory);
        }
        self.available = self.available.wrapping_add(1);
        self.offered |= 1 << head;
        Ok(())
    }

    // The next buffer the device returned and the byte count it reports.
    fn complete(&mut self, memory: &impl Memory) -> Result<Option<(usize, usize)>, Error> {
        let ring = self.direction.ring() + 1;
        if self.reported == self.used {
            let reported = memory.read_index(ring).ok_or(Error::Memory)?;
            if reported.wrapping_sub(self.used) > self.published.wrapping_sub(self.used) {
                return Err(Error::Completion);
            }
            fence(Ordering::Acquire);
            self.reported = reported;
            if reported == self.used {
                return Ok(None);
            }
        }
        let slot = usize::from(self.used % DEPTH);
        let mut entry = [0; USED_ELEMENT_BYTES];
        if !memory.read(
            ring,
            split::RING_ELEMENTS + slot * USED_ELEMENT_BYTES,
            &mut entry,
        ) {
            return Err(Error::Memory);
        }
        let [a, b, c, d, bytes @ ..] = entry;
        let head = u32::from_le_bytes([a, b, c, d]) as usize;
        if head >= BATCH || self.held & (1 << head) == 0 {
            return Err(Error::Completion);
        }
        self.held &= !(1 << head);
        self.used = self.used.wrapping_add(1);
        Ok(Some((head, u32::from_le_bytes(bytes) as usize)))
    }
}

#[cfg(test)]
mod tests {
    use super::{Received, Stream};
    use crate::net::{Direction, Error, HEADER_BYTES, MAX_FRAME, MIN_FRAME, PAGES, PAIRS};
    use crate::split::{Memory, RING_ELEMENTS, RING_INDEX, USED_ELEMENT_BYTES};

    struct Pages(Vec<[u8; 4096]>);

    impl Memory for Pages {
        fn write(&mut self, page: usize, offset: usize, bytes: &[u8]) -> bool {
            self.0[page][offset..][..bytes.len()].copy_from_slice(bytes);
            true
        }

        fn write_index(&mut self, page: usize, offset: usize, value: u16) -> bool {
            self.write(page, offset, &value.to_le_bytes())
        }

        fn read_index(&self, page: usize) -> Option<u16> {
            let mut index = [0; 2];
            self.read(page, RING_INDEX, &mut index)
                .then_some(u16::from_le_bytes(index))
        }

        fn read(&self, page: usize, offset: usize, bytes: &mut [u8]) -> bool {
            bytes.copy_from_slice(&self.0[page][offset..][..bytes.len()]);
            true
        }
    }

    impl Pages {
        fn complete(&mut self, index: u16, head: u32, bytes: usize) {
            let mut entry = [0; USED_ELEMENT_BYTES];
            entry[..4].copy_from_slice(&head.to_le_bytes());
            entry[4..].copy_from_slice(&(bytes as u32).to_le_bytes());
            let slot = usize::from(index % 32);
            self.write(1, RING_ELEMENTS + slot * USED_ELEMENT_BYTES, &entry);
            self.write_index(1, RING_INDEX, index.wrapping_add(1));
        }
    }

    #[test]
    fn a_device_returns_buffers_in_any_order_but_each_once() {
        let mut pages = Pages(vec![[0; 4096]; PAGES]);
        let mut stream = Stream::new(Direction::Receive, [[4096; 2]; PAIRS]);
        let mut frame = [0; MAX_FRAME];
        assert!(stream.refill(&mut pages).is_ok(), "every buffer is free");
        let mut index = 0;
        for round in 0..3 {
            for head in [31, 7, 0] {
                let length = MIN_FRAME + round + head as usize;
                pages.complete(index, head, HEADER_BYTES + length);
                index += 1;
                assert!(
                    matches!(stream.receive(&pages, &mut frame), Ok(Received::Frame(got)) if got == length),
                    "buffer {head} came back with {length} bytes"
                );
            }
            assert!(
                matches!(stream.receive(&pages, &mut frame), Ok(Received::Pending)),
                "nothing more was returned"
            );
            if round < 2 {
                assert!(stream.refill(&mut pages).is_ok(), "three buffers are free");
            }
        }
        pages.complete(index, 7, HEADER_BYTES + MIN_FRAME);
        assert!(
            matches!(stream.receive(&pages, &mut frame), Err(Error::Completion)),
            "a buffer the driver holds was accepted"
        );
        pages.complete(index, 8, HEADER_BYTES + MAX_FRAME + 1);
        assert!(
            matches!(stream.receive(&pages, &mut frame), Err(Error::Completion)),
            "a frame longer than its buffer was accepted"
        );
    }
}
