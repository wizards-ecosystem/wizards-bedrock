#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

#[cfg_attr(verus_only, verifier::external)]
mod fmt;
pub mod proof;

use memory_object::{MapperEvent, MapperSlot, MapperState};
#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_spec, verus_verify};
use world_tree::NodeRef;

#[verus_verify]
#[derive(Debug)]
pub struct Access<T>(State<T>);

#[verus_verify]
#[derive(Debug)]
pub struct Mapper<P> {
    pub slot: MapperSlot,
    pub process: Option<P>,
}

#[verus_verify]
#[derive(Debug)]
enum State<T> {
    Shared,
    Available(T),
    Preparing(NodeRef),
    Active(NodeRef),
    Retained,
}

#[verus_verify]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PrepareRefusal {
    NotDma,
    Busy,
    Retained,
}

#[verus_verify]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClaimRefusal {
    Denied,
    Full,
}

#[verus_verify]
impl<T> Access<T> {
    #[verus_spec(r => ensures r.shared_object())]
    pub fn shared() -> Self {
        Self(State::Shared)
    }

    #[verus_spec(r => ensures r.available() == Some(pages))]
    pub fn dma(pages: T) -> Self {
        Self(State::Available(pages))
    }

    #[verus_spec(r => ensures
        r is Err ==> *final(self) == *old(self),
        match r {
            Ok(pages) => old(self).available() == Some(pages)
                && proof::idle(slots@) && final(self).preparing() == Some(target),
            Err(PrepareRefusal::NotDma) => old(self).shared_object(),
            Err(PrepareRefusal::Busy) => old(self).outstanding()
                || (old(self).available() is Some && !proof::idle(slots@)),
            Err(PrepareRefusal::Retained) => old(self).quarantined(),
        },
    )]
    pub fn prepare<P>(
        &mut self,
        target: NodeRef,
        slots: &[Mapper<P>],
    ) -> Result<T, PrepareRefusal> {
        if matches!(self.0, State::Available(_)) && !idle(slots) {
            return Err(PrepareRefusal::Busy);
        }
        let mut previous = State::Preparing(target);
        core::mem::swap(&mut self.0, &mut previous);
        let refusal = match previous {
            State::Shared => PrepareRefusal::NotDma,
            State::Available(pages) => return Ok(pages),
            State::Preparing(_) | State::Active(_) => PrepareRefusal::Busy,
            State::Retained => PrepareRefusal::Retained,
        };
        self.0 = previous;
        Err(refusal)
    }

    #[verus_spec(r => ensures
        r == (old(self).preparing() is Some),
        r ==> final(self).active() == old(self).preparing(),
        !r ==> *final(self) == *old(self),
    )]
    #[must_use]
    pub fn admit(&mut self) -> bool {
        let State::Preparing(target) = self.0 else {
            return false;
        };
        self.0 = State::Active(target);
        true
    }

    #[verus_spec(r => ensures
        r == old(self).outstanding(),
        r && drained is None ==> final(self).quarantined(),
        r && drained is Some ==> final(self).available() == drained,
        !r ==> *final(self) == *old(self),
    )]
    #[must_use]
    pub fn retire(&mut self, drained: Option<T>) -> bool {
        if !matches!(self.0, State::Preparing(_) | State::Active(_)) {
            return false;
        }
        self.0 = match drained {
            Some(pages) => State::Available(pages),
            None => State::Retained,
        };
        true
    }

    #[verus_spec(r => ensures r == proof::permitted(*self, borrower))]
    fn permits(&self, borrower: NodeRef) -> bool {
        match self.0 {
            State::Shared => true,
            State::Active(target) => {
                target.node == borrower.node && target.generation == borrower.generation
            }
            _ => false,
        }
    }
}

verus! {

pub fn idle<P>(slots: &[Mapper<P>]) -> (r: bool)
    ensures
        r == proof::idle(slots@),
{
    let mut i = 0;
    while i < slots.len()
        invariant
            i <= slots.len(),
            forall|j: int| 0 <= j < i ==> proof::released((#[trigger] slots@[j]).slot),
        decreases slots.len() - i,
    {
        if !matches!(slots[i].slot.state(), MapperState::Free | MapperState::Retired) {
            return false;
        }
        i += 1;
    }
    true
}

impl<T> Access<T> {
    pub fn claim<P>(
        &self,
        borrower: NodeRef,
        process: P,
        slots: &mut [Mapper<P>],
    ) -> (r: Result<(usize, u32), ClaimRefusal>)
        ensures
            r is Err ==> final(slots)@ == old(slots)@,
            match r {
                Ok((i, generation)) => proof::permitted(*self, borrower)
                    && proof::reserved_once(
                        old(slots)@, final(slots)@, i as int, process, generation,
                    ),
                Err(ClaimRefusal::Denied) => !proof::permitted(*self, borrower),
                Err(ClaimRefusal::Full) => proof::permitted(*self, borrower)
                    && proof::full(old(slots)@, old(slots)@.len() as int),
            },
    {
        if !self.permits(borrower) {
            return Err(ClaimRefusal::Denied);
        }
        let mut i = 0;
        while i < slots.len()
            invariant
                proof::permitted(*self, borrower),
                slots@ == old(slots)@,
                i <= slots.len(),
                proof::full(slots@, i as int),
            decreases slots.len() - i,
        {
            if let Ok(slot) = slots[i].slot.next(MapperEvent::Claim) {
                slots[i] = Mapper { slot, process: Some(process) };
                return Ok((i, slot.generation()));
            }
            i += 1;
        }
        Err(ClaimRefusal::Full)
    }
}

}
