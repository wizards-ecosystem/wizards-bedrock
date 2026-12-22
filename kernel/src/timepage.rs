use core::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};

use native_abi::timepage::{Constants, NOW_NS, constants, mode};
use ring_proto::SharedLayout;
use world_tree::Epoch;
use wost::mm::pool::ArenaFrame;
use wost::mm::{SharedFrame, SharedRing};
use wost::sync::{Leaf, SpinLock};
use x86_paging::PAGE_SIZE;

use crate::time;

pub(crate) const PRECISION_NS: u64 = time::NANOSECONDS_PER_MS;

// The root's precision times a power of two, so of any two worlds' grids one refines the other.
pub(crate) fn is_ladder_precision(precision_ns: u64) -> bool {
    precision_ns.is_multiple_of(PRECISION_NS) && (precision_ns / PRECISION_NS).is_power_of_two()
}

// The refresh never runs faster than once a millisecond, however fine the precision.
const MIN_REFRESH_NS: u64 = time::NANOSECONDS_PER_MS;

const FIRST_GENERATION: u64 = 1;

// The two halves of `NOW_NS`, the only words written after the page is mapped.
type PageWords = SharedRing<2>;

// One per registry entry: started when its world is prepared and stopped before its arena goes.
#[derive(Debug)]
pub(crate) struct WorldClock {
    epoch: AtomicI64,
    precision_ns: AtomicU64,
    served_ns: AtomicU64,
    // The world sees time move only where its log says so.
    recorded: AtomicBool,
    page: SpinLock<Leaf, Option<PageWords>>,
}

impl WorldClock {
    pub(crate) const fn new() -> Self {
        Self {
            epoch: AtomicI64::new(0),
            precision_ns: AtomicU64::new(PRECISION_NS),
            served_ns: AtomicU64::new(0),
            recorded: AtomicBool::new(false),
            page: SpinLock::new(None),
        }
    }

    // The page is a frame of the world it serves, and its time starts at 0.
    pub(crate) fn start(
        &self,
        precision_ns: u64,
        recorded: bool,
        frame: ArenaFrame,
        home: ArenaFrame,
    ) -> Result<(), Error> {
        let layout = SharedLayout::new(PAGE_SIZE as usize, [NOW_NS, NOW_NS + 4])
            .map_err(|_| Error::Absent)?;
        let mut page = frame
            .share(home)
            .into_ring(layout)
            .map_err(|_| Error::Absent)?;

        let mode = match (recorded, time::is_calibrated()) {
            (true, _) => mode::RECORDED,
            (false, true) => mode::NORMAL,
            (false, false) => mode::NONE,
        };
        let constants = Constants {
            page_bytes: PAGE_SIZE as u32,
            mode,
            precision_ns,
            generation: FIRST_GENERATION,
        };
        write(&mut page, 0, &constants.encode());

        self.precision_ns.store(precision_ns, Ordering::Release);
        self.served_ns.store(0, Ordering::Release);
        self.recorded.store(recorded, Ordering::Release);
        self.resume_at(0);
        *self.page.lock_leaf() = Some(page);
        Ok(())
    }

    // The world's frames go back once every space that mapped the page has dropped it.
    pub(crate) fn stop(&self) {
        // Dropped after the guard, because releasing the frames takes the pool's leaf locks.
        let page = self.page.lock_leaf().take();
        drop(page);
    }

    pub(crate) fn is_recorded(&self) -> bool {
        self.recorded.load(Ordering::Acquire)
    }

    // What the world may see now: a recorded one, only what `advance` last served.
    pub(crate) fn now_ns(&self) -> u64 {
        if self.is_recorded() {
            return self.served_ns.load(Ordering::Acquire);
        }
        self.advance()
    }

    // The host time by which this world's deadlines pass, so a recorded one never acts on a time
    // it was not served.
    pub(crate) fn decision_ns(&self) -> u64 {
        if self.is_recorded() {
            return self.to_host_ns(self.now_ns());
        }
        time::now_ns()
    }

    // Rounded down to the precision and raised by a maximum, so no reader sees time go back.
    pub(crate) fn advance(&self) -> u64 {
        let rounded = self.to_world_ns(time::now_ns());
        let served = self.served_ns.load(Ordering::Acquire);
        if rounded <= served {
            return served;
        }
        self.raise(rounded)
    }

    // A replay's clock takes the values of its log; `false` for one no recorded clock served here.
    pub(crate) fn serve(&self, now_ns: u64) -> bool {
        let is_next = now_ns >= self.served_ns.load(Ordering::Acquire)
            && now_ns.is_multiple_of(self.precision_ns());
        if is_next {
            self.raise(now_ns);
        }
        is_next
    }

    fn raise(&self, now_ns: u64) -> u64 {
        let page = self.page.lock_leaf();
        let Some(page) = page.as_ref() else {
            return self.served_ns.load(Ordering::Acquire);
        };
        let Some(served) = page.raise_u64(NOW_NS, now_ns) else {
            panic!("the time page lost its now word");
        };
        self.served_ns.store(served, Ordering::Release);
        served
    }

    pub(crate) fn captured_ns(&self) -> u64 {
        if self.is_recorded() {
            return self.now_ns();
        }
        self.epoch().captured(time::now_ns(), self.precision_ns())
    }

    // The only way a world time becomes host time: rounded up to a served value, `u64::MAX` kept.
    pub(crate) fn to_host_ns(&self, world_ns: u64) -> u64 {
        self.epoch().due(world_ns, self.precision_ns())
    }

    pub(crate) fn to_world_ns(&self, host_ns: u64) -> u64 {
        self.epoch().read(host_ns, self.precision_ns())
    }

    // `served` is the first value a replay's log gives; any other world reads the host clock.
    pub(crate) fn inherit(&self, elapsed: u64, identity: u64, served: Option<u64>) {
        {
            let mut page = self.page.lock_leaf();
            let page = page
                .as_mut()
                .unwrap_or_else(|| panic!("a new world has no clock page"));
            write(page, constants::GENERATION, &identity.to_le_bytes());
        }
        self.resume_at(elapsed);
        match served {
            Some(now_ns) => self.raise(now_ns),
            None => self.advance(),
        };
    }

    // Runs from the last served time on, which a replay reaches at a host time of its own. A deadline
    // kept as host time from before this is wrong.
    pub(crate) fn go_on(&self) {
        self.resume_at(self.now_ns());
    }

    fn resume_at(&self, elapsed: u64) {
        let Epoch(steps) = Epoch::resume(time::now_ns(), self.precision_ns(), elapsed);
        self.epoch.store(steps, Ordering::Release);
    }

    fn epoch(&self) -> Epoch {
        Epoch(self.epoch.load(Ordering::Acquire))
    }

    // Kept for a recorded world too, whose killed program may enter the kernel in no other way.
    pub(crate) fn refresh_interval_ns(&self) -> u64 {
        self.precision_ns().max(MIN_REFRESH_NS)
    }

    pub(crate) fn precision_ns(&self) -> u64 {
        self.precision_ns.load(Ordering::Acquire)
    }

    // A space keeps its own reference, so the page outlives every leaf naming it.
    pub(crate) fn frame(&self) -> Option<SharedFrame> {
        self.page.lock_leaf().as_ref().map(PageWords::frame)
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn page_now_ns(&self) -> Option<u64> {
        self.page.lock_leaf().as_ref()?.load_acquire_u64(NOW_NS)
    }

    #[cfg(feature = "selftest")]
    pub(crate) fn page_address(&self) -> Option<wost::mm::PhysicalAddress> {
        Some(self.page.lock_leaf().as_ref()?.address())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Error {
    Absent,
}

impl core::fmt::Display for Error {
    fn fmt(&self, formatter: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Absent => formatter.write_str("no time page was built"),
        }
    }
}

impl core::error::Error for Error {}

fn write(page: &mut PageWords, at: usize, bytes: &[u8]) {
    assert!(
        page.write_payload_at(at, bytes),
        "an internal time-page field was outside the shared page"
    );
}
