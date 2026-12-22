// Orders hold only between numbers less than 2^31 apart; a window test holds for any number.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SequenceNumber(pub u32);

impl SequenceNumber {
    #[must_use]
    pub const fn advance(self, count: u32) -> Self {
        Self(self.0.wrapping_add(count))
    }

    pub const fn distance_from(self, earlier: Self) -> i32 {
        self.0.wrapping_sub(earlier.0).cast_signed()
    }

    pub const fn count_since(self, earlier: Self) -> u32 {
        self.0.wrapping_sub(earlier.0)
    }

    pub const fn is_before(self, other: Self) -> bool {
        self.distance_from(other) < 0
    }

    pub const fn is_at_or_before(self, other: Self) -> bool {
        self.distance_from(other) <= 0
    }

    pub const fn is_in_window(self, start: Self, length: u32) -> bool {
        self.0.wrapping_sub(start.0) < length
    }
}
