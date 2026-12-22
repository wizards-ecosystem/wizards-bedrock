#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Queue<T, const N: usize> {
    entries: [Option<T>; N],
    head: usize,
    length: usize,
}

// Each entry comes with its slot, which names the entry's bytes where a queue has storage.
impl<T: Copy, const N: usize> Queue<T, N> {
    pub(crate) const EMPTY: Self = Self {
        entries: [None; N],
        head: 0,
        length: 0,
    };

    pub(crate) const fn is_empty(&self) -> bool {
        self.length == 0
    }

    pub(crate) const fn is_full(&self) -> bool {
        self.length == N
    }

    pub(crate) fn push(&mut self, value: T) -> Option<usize> {
        if self.is_full() {
            return None;
        }
        let slot = (self.head + self.length) % N;
        self.entries[slot] = Some(value);
        self.length += 1;
        Some(slot)
    }

    pub(crate) fn front(&self) -> Option<T> {
        self.entries[self.head]
    }

    pub(crate) fn pop(&mut self) -> Option<(usize, T)> {
        let slot = self.head;
        let value = self.entries[slot].take()?;
        self.head = (slot + 1) % N;
        self.length -= 1;
        Some((slot, value))
    }
}
