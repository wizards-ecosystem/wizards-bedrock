use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};

use virtio::{net, split};
use wost::mm::{DmaSegment, allocate_contiguous};

use super::{Device, Error, time};

const COMMAND: usize = 1024;
const ACKNOWLEDGE: usize = 1024;
const QUEUE_PAIRS: [u8; 2] = [4, 0];

pub(super) fn allocate_control(segments: &mut Vec<DmaSegment>) -> Result<(), Error> {
    let allocate = || {
        allocate_contiguous(1, 1)
            .and_then(DmaSegment::zeroed)
            .ok_or(Error::Memory)
    };
    let pages = [allocate()?, allocate()?];
    segments.try_reserve(2).map_err(|_| Error::Memory)?;
    segments.extend(pages);
    Ok(())
}

impl Device {
    pub(super) fn enable_network_pairs(
        &mut self,
        index: u16,
        doorbell: usize,
        pages: &mut [DmaSegment; 2],
        pairs: u16,
    ) -> Result<(), Error> {
        let [outbound, inbound] = pages;
        let request = outbound.address().ok_or(Error::Memory)?.get() + COMMAND as u64;
        let reply = inbound.address().ok_or(Error::Memory)?.get() + ACKNOWLEDGE as u64;
        let mut control = outbound.access().ok_or(Error::Memory)?;
        let mut used = inbound.access().ok_or(Error::Memory)?;
        let [low, high] = pairs.to_le_bytes();
        if !control.write_at(COMMAND, &[QUEUE_PAIRS[0], QUEUE_PAIRS[1], low, high])
            || !control.write_at(0, &split::descriptor(request, 4, false, Some(1)))
            || !control.write_at(
                split::DESCRIPTOR_BYTES,
                &split::descriptor(reply, 1, true, None),
            )
            || !control.write_u16(net::AVAILABLE + split::RING_ELEMENTS, 0)
            || !used.write_at(ACKNOWLEDGE, &[u8::MAX])
        {
            return Err(Error::Memory);
        }
        fence(Ordering::Release);
        if !control.write_u16(net::AVAILABLE + split::RING_INDEX, 1) {
            return Err(Error::Memory);
        }
        let notify = self.transport.notify.region.bar();
        self.bar(notify)
            .ok_or(Error::Queue)?
            .write_u16(doorbell, index)?;
        let deadline = time::now_ns().saturating_add(100_000_000);
        for _ in 0..1_000_000 {
            match used.read_u16(split::RING_INDEX).ok_or(Error::Memory)? {
                0 if time::now_ns() < deadline => core::hint::spin_loop(),
                1 => {
                    fence(Ordering::Acquire);
                    let mut completion = [0; split::USED_ELEMENT_BYTES];
                    let mut status = [u8::MAX];
                    if !used.read_at(split::RING_ELEMENTS, &mut completion)
                        || !used.read_at(ACKNOWLEDGE, &mut status)
                    {
                        return Err(Error::Memory);
                    }
                    if completion == [0, 0, 0, 0, 1, 0, 0, 0] && status == [0] {
                        return Ok(());
                    }
                    return Err(Error::Queue);
                }
                _ => break,
            }
        }
        Err(Error::Queue)
    }
}
