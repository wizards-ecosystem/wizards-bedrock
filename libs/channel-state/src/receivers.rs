use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::prelude::*;

verus! {

pub const ARMED: usize = 8;

#[derive(Debug)]
pub struct Receivers<Id> {
    slots: [Option<Id>; ARMED],
    count: usize,
}

impl<Id> Receivers<Id> {
    #[verifier::type_invariant]
    closed spec fn packed(self) -> bool {
        packed(self.slots, self.count)
    }

    pub closed spec fn readers(self) -> Seq<Id> {
        readers(self.slots, self.count)
    }

    pub fn slots(&self) -> (out: &[Option<Id>; ARMED])
        ensures
            forall|i: int| 0 <= i < ARMED ==> #[trigger] out@[i] ==
                if i < self.readers().len() { Some(self.readers()[i]) } else { None },
    {
        proof { use_type_invariant(self); }
        &self.slots
    }
}

impl<Id: Copy> Receivers<Id> {
    pub exec const EMPTY: Self = Self { slots: [None; ARMED], count: 0 };

    pub fn push(&mut self, reader: Id) -> (accepted: bool)
        ensures
            accepted == (old(self).readers().len() < ARMED),
            final(self).readers() == if accepted {
                old(self).readers().push(reader)
            } else { old(self).readers() },
    {
        proof { use_type_invariant(&*self); }
        if self.count == ARMED {
            return false;
        }
        append(&mut self.slots, &mut self.count, reader);
        true
    }

    pub fn remove(&mut self, at: usize) -> (removed: Option<Id>)
        ensures
            if at < old(self).readers().len() {
                removed == Some(old(self).readers()[at as int]) &&
                final(self).readers() == old(self).readers().remove(at as int)
            } else {
                removed.is_none() && *final(self) == *old(self)
            },
    {
        proof { use_type_invariant(&*self); }
        if at >= self.count {
            return None;
        }
        let removed = self.slots[at];
        shift(&mut self.slots, &mut self.count, at);
        removed
    }
}

spec fn packed<Id>(slots: [Option<Id>; ARMED], count: usize) -> bool {
    &&& count <= ARMED
    &&& forall|i: int| 0 <= i < ARMED ==> (#[trigger] slots@[i] is Some) == (i < count)
}

spec fn readers<Id>(slots: [Option<Id>; ARMED], count: usize) -> Seq<Id> {
    Seq::new(count as nat, |i: int| slots@[i]->Some_0)
}

fn append<Id: Copy>(slots: &mut [Option<Id>; ARMED], count: &mut usize, reader: Id)
    requires
        packed(*old(slots), *old(count)),
        *old(count) < ARMED,
    ensures
        packed(*final(slots), *final(count)),
        readers(*final(slots), *final(count)) == readers(*old(slots), *old(count)).push(reader),
    no_unwind
{
    slots[*count] = Some(reader);
    proof {
        assert(readers(*slots, (*count + 1) as usize) =~= readers(*old(slots), *old(count)).push(reader));
    }
    *count += 1;
}

fn shift<Id: Copy>(slots: &mut [Option<Id>; ARMED], count: &mut usize, at: usize)
    requires
        packed(*old(slots), *old(count)),
        at < *old(count),
    ensures
        packed(*final(slots), *final(count)),
        readers(*final(slots), *final(count)) == readers(*old(slots), *old(count)).remove(at as int),
    no_unwind
{
    let end = *count - 1;
    let mut i = at;
    while i < end
        invariant
            at <= i <= end < ARMED,
            end + 1 == *old(count),
            packed(*old(slots), *old(count)),
            forall|j: int| 0 <= j < ARMED ==> #[trigger] slots@[j] ==
                if at <= j < i { old(slots)@[j + 1] } else { old(slots)@[j] },
        decreases end - i,
    {
        slots[i] = slots[i + 1];
        i += 1;
    }
    slots[i] = None;
    proof {
        assert(readers(*slots, end) =~= readers(*old(slots), *old(count)).remove(at as int));
    }
    *count = end;
}

} // verus!
