use core::sync::atomic::{AtomicU64, Ordering, fence};

use memory_map::CRASH_LOG_BYTES;

use super::direct::CACHE_LINE;
use super::{PhysicalAddress, direct_pointer};
use crate::arch::current::cpu;
use crate::boot::MemoryMap;

// The physical address while nobody holds the region, zero otherwise.
static IDLE: AtomicU64 = AtomicU64::new(0);

pub(super) fn publish(map: &MemoryMap) {
    if let Some(address) = map.crash_log() {
        IDLE.store(address, Ordering::Release);
    }
}

// Memory of the previous boot, so its first bytes are whatever that boot, firmware or nobody left.
#[derive(Debug)]
#[must_use = "a dropped region records nothing until the next boot"]
pub struct CrashLog {
    address: u64,
    bytes: &'static mut [u8],
}

// Never waits, so the panic reporter may call it.
pub fn take() -> Option<CrashLog> {
    let address = IDLE.swap(0, Ordering::AcqRel);
    if address == 0 {
        return None;
    }
    let base = direct_pointer(PhysicalAddress::new(address)?, CRASH_LOG_BYTES)?;
    // SAFETY: the map reserves these direct-mapped bytes for this region alone: the allocator, a
    // device mapping and a firmware read all refuse them. The swap makes this the only handle.
    let bytes = unsafe { core::slice::from_raw_parts_mut(base, CRASH_LOG_BYTES as usize) };
    Some(CrashLog { address, bytes })
}

impl CrashLog {
    pub const fn bytes(&self) -> &[u8] {
        self.bytes
    }

    pub const fn bytes_mut(&mut self) -> &mut [u8] {
        self.bytes
    }

    // A platform reset drops dirty cache lines, so the bytes go to memory before the next taker.
    pub fn commit(self) {
        for line in self.bytes.chunks(CACHE_LINE) {
            // SAFETY: the line starts inside the region, which the direct map covers for good.
            unsafe { cpu::flush_cache_line(line.as_ptr()) };
        }
        fence(Ordering::SeqCst);
        IDLE.store(self.address, Ordering::Release);
    }
}
