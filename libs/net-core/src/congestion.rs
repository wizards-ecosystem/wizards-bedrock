use crate::sequence::SequenceNumber;

const DUPLICATES_BEFORE_RETRANSMIT: u8 = 3;
const MAXIMUM_WINDOW: u32 = 1 << 30;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Phase {
    Open,
    // Each holds the highest number sent when the loss was found.
    FastRecovery(SequenceNumber),
    Timeout(SequenceNumber),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Congestion {
    segment: u32,
    window: u32,
    threshold: u32,
    counted: u32,
    duplicates: u8,
    phase: Phase,
    timed_out: bool,
}

impl Congestion {
    pub(crate) const fn new(segment: u32) -> Self {
        Self {
            segment,
            window: initial_window(segment),
            threshold: MAXIMUM_WINDOW,
            counted: 0,
            duplicates: 0,
            phase: Phase::Open,
            timed_out: false,
        }
    }

    pub(crate) const fn after_lost_syn(segment: u32) -> Self {
        let mut congestion = Self::new(segment);
        congestion.window = segment;
        congestion
    }

    pub(crate) const fn window(&self) -> u32 {
        self.window
    }

    pub(crate) fn restart_after_idle(&mut self) {
        self.window = self.window.min(initial_window(self.segment));
        self.counted = 0;
    }

    // True when the first unacknowledged segment must be sent again.
    pub(crate) fn acknowledge(
        &mut self,
        count: u32,
        unacknowledged: SequenceNumber,
        highest: SequenceNumber,
    ) -> bool {
        self.duplicates = 0;
        self.timed_out = false;
        match self.phase {
            Phase::FastRecovery(until) if unacknowledged.is_before(until) => {
                let returned = if count >= self.segment {
                    self.segment
                } else {
                    0
                };
                self.window = (self.window.saturating_sub(count) + returned).max(self.segment);
                return true;
            }
            Phase::FastRecovery(_) => {
                let flight = highest.count_since(unacknowledged);
                self.window = self
                    .threshold
                    .min(flight.max(self.segment).saturating_add(self.segment));
                self.counted = 0;
                self.phase = Phase::Open;
                return false;
            }
            // Duplicates of `until` itself answer copies sent after the timeout, not a new loss.
            Phase::Timeout(until) if until.is_before(unacknowledged) => self.phase = Phase::Open,
            Phase::Timeout(_) | Phase::Open => {}
        }
        if self.window < self.threshold {
            self.grow(count.min(self.segment));
        } else {
            self.counted = self.counted.saturating_add(count);
            if self.counted >= self.window {
                self.counted -= self.window;
                self.grow(self.segment);
            }
        }
        false
    }

    // True when the first unacknowledged segment must be sent again.
    pub(crate) fn acknowledge_duplicate(
        &mut self,
        unacknowledged: SequenceNumber,
        highest: SequenceNumber,
    ) -> bool {
        match self.phase {
            Phase::Open => {
                self.duplicates += 1;
                if self.duplicates < DUPLICATES_BEFORE_RETRANSMIT {
                    return false;
                }
                self.duplicates = 0;
                self.reduce_threshold(highest.count_since(unacknowledged));
                self.window = self.threshold + 3 * self.segment;
                self.phase = Phase::FastRecovery(highest);
                true
            }
            Phase::FastRecovery(until) => {
                // A peer that invents duplicates gains no more than the segments that were in flight.
                let limit = self.threshold + until.count_since(unacknowledged);
                if self.window < limit {
                    self.grow(self.segment);
                }
                false
            }
            Phase::Timeout(_) => false,
        }
    }

    pub(crate) fn time_out(&mut self, flight: u32, highest: SequenceNumber) {
        if !self.timed_out {
            self.reduce_threshold(flight);
        }
        self.timed_out = true;
        self.window = self.segment;
        self.counted = 0;
        self.duplicates = 0;
        self.phase = Phase::Timeout(highest);
    }

    fn reduce_threshold(&mut self, flight: u32) {
        self.threshold = (flight / 2).clamp(2 * self.segment, MAXIMUM_WINDOW);
    }

    fn grow(&mut self, count: u32) {
        self.window = self.window.saturating_add(count).min(MAXIMUM_WINDOW);
    }
}

const fn initial_window(segment: u32) -> u32 {
    match segment {
        0..=1095 => 4 * segment,
        1096..=2190 => 3 * segment,
        _ => 2 * segment,
    }
}
