const CAPACITY: usize = 4;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Span {
    start: usize,
    end: usize,
}

// Offsets from the next expected byte: sorted, disjoint, never touching, packed at the front.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct Ranges([Option<Span>; CAPACITY]);

impl Ranges {
    pub const fn is_empty(&self) -> bool {
        self.0[0].is_none()
    }

    pub fn insert(&mut self, offset: usize, length: usize) {
        if length == 0 {
            return;
        }
        let mut carried = Span {
            start: offset,
            end: offset.saturating_add(length),
        };
        let mut merged = Self::default();
        let mut slots = merged.0.iter_mut();
        // With no slot left the farthest range goes; unacknowledged, so the peer sends it again.
        let mut keep = |span| {
            if let Some(slot) = slots.next() {
                *slot = Some(span);
            }
        };
        for span in self.0.into_iter().flatten() {
            if span.end < carried.start {
                keep(span);
            } else if carried.end < span.start {
                keep(core::mem::replace(&mut carried, span));
            } else {
                carried.start = carried.start.min(span.start);
                carried.end = carried.end.max(span.end);
            }
        }
        keep(carried);
        *self = merged;
    }

    // Removes the range at the next expected byte and moves the rest down by its length.
    #[must_use]
    pub fn take_prefix(&mut self) -> usize {
        let Some(Span { start: 0, end }) = self.0[0] else {
            return 0;
        };
        self.0[0] = None;
        self.0.rotate_left(1);
        for span in self.0.iter_mut().flatten() {
            span.start -= end;
            span.end -= end;
        }
        end
    }
}
