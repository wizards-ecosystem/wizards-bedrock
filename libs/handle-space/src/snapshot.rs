#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

use crate::{Entry, Quota, SLOTS, Slot};

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub struct Saved {
    pub tag: u8,
    pub generation: u64,
    pub memory: Option<(u8, u32)>,
}

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub struct Binding {
    pub entry: Entry,
    pub memory: Option<(u8, u32)>,
}

#[verus_verify]
impl Binding {
    #[verus_spec(r =>
        ensures
            match r {
                Some(saved) => crate::proof::corresponds(saved, self),
                None => self.entry is Moving,
            },
    )]
    const fn save(self) -> Option<Saved> {
        let (tag, generation) = match self.entry {
            Entry::Free(generation) => (0, generation),
            Entry::Live(generation) => (1, generation),
            Entry::Retired => (2, 0),
            Entry::Moving(_) => return None,
        };
        Some(Saved {
            tag,
            generation,
            memory: self.memory,
        })
    }
}

#[verus_verify]
#[derive(Debug)]
pub struct Restoration {
    pub(crate) capacity: u32,
    pub(crate) allowed: u32,
    pub(crate) next: u32,
    pub(crate) seen: u64,
    pub(crate) counts: u64,
}

#[verus_verify]
impl Restoration {
    #[verus_spec(r =>
        ensures r.starts(capacity, allowed),
    )]
    pub const fn new(capacity: u32, allowed: u32) -> Self {
        Self {
            capacity,
            allowed,
            next: 0,
            seen: 0,
            counts: Quota::EMPTY,
        }
    }

    #[verus_spec(r =>
        ensures
            match r {
                Some(saved) => old(self).accepts(index, saved)
                    && old(self).installed(*final(self), saved, source),
                None => *final(self) == *old(self)
                    && forall|saved: Saved| #[trigger] crate::proof::corresponds(saved, source)
                        ==> !old(self).accepts(index, saved),
            },
    )]
    pub fn capture(&mut self, index: u32, source: Binding) -> Option<Saved> {
        let saved = source.save()?;
        self.install(index, saved)?;
        Some(saved)
    }

    #[verus_spec(r =>
        ensures
            match r {
                Some(restored) => old(self).accepts(index, saved)
                    && old(self).installed(*final(self), saved, restored),
                None => !old(self).accepts(index, saved) && *final(self) == *old(self),
            },
    )]
    pub fn install(&mut self, index: u32, saved: Saved) -> Option<Binding> {
        proof! {
            use_type_invariant(&*self);
        }
        if index != self.next || index >= self.capacity || self.capacity > SLOTS {
            return None;
        }
        let generation = Slot::new(index, saved.generation)?.generation();
        let mut seen = self.seen;
        let entry = match (saved.tag, saved.memory) {
            (0, None) => Entry::Free(generation),
            (1, Some((record, rights))) if record < 64 && rights & self.allowed == rights => {
                let bit = 1u64 << u64::from(record);
                if seen & bit != 0 {
                    return None;
                }
                proof! {
                    crate::proof::lemma_claim_record(seen, record);
                }
                seen |= bit;
                Entry::Live(generation)
            }
            (2, None) if generation == 0 => Entry::Retired,
            _ => return None,
        };
        let counts = if saved.tag == 0 {
            self.counts
        } else {
            Quota::take(self.counts, self.capacity as usize)?
        };
        self.seen = seen;
        self.next += 1;
        self.counts = counts;
        Some(Binding {
            entry,
            memory: saved.memory,
        })
    }

    #[verus_spec(r =>
        ensures r == self.finished(),
    )]
    pub const fn finish(self) -> Option<u64> {
        if self.next == self.capacity {
            Some(self.counts)
        } else {
            None
        }
    }
}
