pub(crate) const SECOND_NS: u64 = 1_000_000_000;
const MINIMUM_TIMEOUT_NS: u64 = SECOND_NS;
const MAXIMUM_TIMEOUT_NS: u64 = 60 * SECOND_NS;
const TIMEOUT_AFTER_LOST_SYN_NS: u64 = 3 * SECOND_NS;
const CLOCK_GRANULARITY_NS: u64 = 1_000_000;
// Doubling the minimum this often passes the maximum.
const MAXIMUM_DOUBLINGS: u8 = 6;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Estimate {
    smoothed: u64,
    variation: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct RoundTrip {
    estimate: Option<Estimate>,
    timeout: u64,
}

impl RoundTrip {
    pub(crate) const fn new() -> Self {
        Self {
            estimate: None,
            timeout: MINIMUM_TIMEOUT_NS,
        }
    }

    pub(crate) const fn after_lost_syn() -> Self {
        Self {
            estimate: None,
            timeout: TIMEOUT_AFTER_LOST_SYN_NS,
        }
    }

    pub(crate) const fn timeout(&self) -> u64 {
        self.timeout
    }

    pub(crate) fn backed_off(&self, doublings: u8) -> u64 {
        self.timeout
            .saturating_mul(1 << doublings.min(MAXIMUM_DOUBLINGS))
            .min(MAXIMUM_TIMEOUT_NS)
    }

    pub(crate) fn sample(&mut self, elapsed: u64) {
        let estimate = self.estimate.map_or(
            Estimate {
                smoothed: elapsed,
                variation: elapsed / 2,
            },
            |Estimate {
                 smoothed,
                 variation,
             }| Estimate {
                variation: variation - variation / 4 + smoothed.abs_diff(elapsed) / 4,
                smoothed: smoothed - smoothed / 8 + elapsed / 8,
            },
        );
        self.estimate = Some(estimate);
        let margin = estimate
            .variation
            .saturating_mul(4)
            .max(CLOCK_GRANULARITY_NS);
        self.timeout = estimate
            .smoothed
            .saturating_add(margin)
            .clamp(MINIMUM_TIMEOUT_NS, MAXIMUM_TIMEOUT_NS);
    }
}
