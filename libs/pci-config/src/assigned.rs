use crate::{Address, BARS, Bar, Class, HeaderType, Window};

const DISPLAY: u8 = 3;
const PAGE: u64 = 4096;
// One masked vector sends one message and one already on its way. More are writes a guest made its
// device aim at its own interrupt route.
const UNTAKEN_LIMIT: u32 = 8;

// Whether a function shares neither its slot nor its link with another, so all it sends passes the
// remapping unit under its own number. `near` says that it is on bus 0 or one bridge below.
pub const fn is_assignable(at: Address, header: HeaderType, class: Class, near: bool) -> bool {
    let alone = !header.is_multifunction() && at.function() == 0;
    header.layout() == 0 && class.class != DISPLAY && alone && near
}

// Lays the memory BARs out from `start`, each at a multiple of its size. Answers each register, the
// address with its type bits, and its size. Refuses a port BAR, one that is not whole pages, and
// more than `bytes` in all.
pub fn place_windows(
    windows: [Option<Window>; BARS],
    start: u64,
    bytes: u64,
) -> Option<[(u64, u64); BARS]> {
    let limit = start.checked_add(bytes)?;
    let mut end = start;
    let mut placed = [(0, 0); BARS];
    for (slot, window) in placed.iter_mut().zip(windows) {
        let Some(Window { bar, size }) = window else {
            continue;
        };
        let (wide, prefetchable) = match bar {
            Bar::Memory {
                wide, prefetchable, ..
            } => (wide, prefetchable),
            Bar::Absent => continue,
            Bar::Io { .. } => return None,
        };
        if size == 0 || !size.is_multiple_of(PAGE) {
            return None;
        }
        let at = end.checked_next_multiple_of(size)?;
        end = at.checked_add(size).filter(|end| *end <= limit)?;
        *slot = (
            at | u64::from(wide) << 2 | u64::from(prefetchable) << 3,
            size,
        );
    }
    Some(placed)
}

// The messages of a guest's device that no run of the guest has taken.
#[derive(Default, Debug)]
pub struct Untaken(u32);

impl Untaken {
    pub const fn take(&mut self) {
        self.0 = 0;
    }

    #[must_use = "a refused message means the guest forges them"]
    pub const fn admit(&mut self) -> bool {
        self.0 = self.0.saturating_add(1);
        self.0 <= UNTAKEN_LIMIT
    }
}
