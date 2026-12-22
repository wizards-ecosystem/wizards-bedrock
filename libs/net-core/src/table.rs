use core::marker::PhantomData;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Handle<T> {
    index: usize,
    generation: u64,
    kind: PhantomData<T>,
}

impl<T> Handle<T> {
    pub fn index(&self) -> usize {
        self.index
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }
}

#[derive(Debug)]
struct Slot<T> {
    generation: u64,
    value: Option<T>,
}

// A handle works until its value is removed or disowned; no later value answers to it.
#[derive(Debug)]
pub(crate) struct Table<T, const N: usize>([Slot<T>; N]);

impl<T, const N: usize> Table<T, N> {
    pub(crate) const EMPTY: Self = Self(
        [const {
            Slot {
                generation: 0,
                value: None,
            }
        }; N],
    );

    pub(crate) fn has_room(&self) -> bool {
        self.0.iter().any(|slot| slot.value.is_none())
    }

    pub(crate) fn insert(&mut self, value: T) -> Option<Handle<T>> {
        let index = self.0.iter().position(|slot| slot.value.is_none())?;
        let slot = self.0.get_mut(index)?;
        slot.value = Some(value);
        Some(Handle {
            index,
            generation: slot.generation,
            kind: PhantomData,
        })
    }

    pub(crate) fn index_of(&self, handle: Handle<T>) -> Option<usize> {
        let slot = self.0.get(handle.index)?;
        (slot.value.is_some() && slot.generation == handle.generation).then_some(handle.index)
    }

    pub(crate) fn at(&self, index: usize) -> Option<&T> {
        self.0.get(index)?.value.as_ref()
    }

    pub(crate) fn at_mut(&mut self, index: usize) -> Option<&mut T> {
        self.0.get_mut(index)?.value.as_mut()
    }

    pub(crate) fn position(&self, matches: impl Fn(&T) -> bool) -> Option<usize> {
        self.0
            .iter()
            .position(|slot| slot.value.as_ref().is_some_and(&matches))
    }

    // Keeps the value and ends the handle to it.
    pub(crate) fn disown(&mut self, index: usize) {
        if let Some(slot) = self.0.get_mut(index) {
            slot.generation += 1;
        }
    }

    pub(crate) fn clear(&mut self) {
        for index in 0..N {
            self.remove(index);
        }
    }

    pub(crate) fn remove(&mut self, index: usize) {
        if let Some(slot) = self.0.get_mut(index) {
            slot.generation += 1;
            slot.value = None;
        }
    }
}
