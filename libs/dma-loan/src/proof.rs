#[cfg(verus_only)]
use memory_object::{MapperEvent, MapperSlot, MapperState, proof::mapper_listed};
use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::prelude::*;
#[cfg(verus_only)]
use world_tree::NodeRef;

use crate::Access;
#[cfg(verus_only)]
use crate::{Mapper, State};

verus! {

impl<T> Access<T> {
    pub open(crate) spec fn shared_object(self) -> bool {
        self.0 is Shared
    }

    pub open(crate) spec fn available(self) -> Option<T> {
        match self.0 {
            State::Available(pages) => Some(pages),
            _ => None,
        }
    }

    pub open(crate) spec fn preparing(self) -> Option<NodeRef> {
        match self.0 {
            State::Preparing(target) => Some(target),
            _ => None,
        }
    }

    pub open(crate) spec fn active(self) -> Option<NodeRef> {
        match self.0 {
            State::Active(target) => Some(target),
            _ => None,
        }
    }

    pub open(crate) spec fn quarantined(self) -> bool {
        self.0 is Retained
    }

    pub open spec fn outstanding(self) -> bool {
        self.preparing() is Some || self.active() is Some
    }
}

pub open spec fn permitted<T>(access: Access<T>, borrower: NodeRef) -> bool {
    access.shared_object() || access.active() == Some(borrower)
}

pub open spec fn released(slot: MapperSlot) -> bool {
    slot.spec_state() == MapperState::Free || slot.spec_state() == MapperState::Retired
}

pub open spec fn idle<P>(slots: Seq<Mapper<P>>) -> bool {
    forall|i: int| 0 <= i < slots.len() ==> released((#[trigger] slots[i]).slot)
}

pub open spec fn full<P>(slots: Seq<Mapper<P>>, through: int) -> bool {
    forall|i: int| 0 <= i < through ==>
        mapper_listed((#[trigger] slots[i]).slot, MapperEvent::Claim) is None
}

pub open spec fn reserved_once<P>(
    before: Seq<Mapper<P>>,
    after: Seq<Mapper<P>>,
    i: int,
    process: P,
    generation: u32,
) -> bool {
    &&& 0 <= i < before.len()
    &&& before.len() == after.len()
    &&& full(before, i)
    &&& mapper_listed(before[i].slot, MapperEvent::Claim) == Some(after[i].slot)
    &&& after[i].process == Some(process)
    &&& after[i].slot.spec_generation() == generation
    &&& after == before.update(i, after[i])
}

}
