#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

use crate::Budgets;

#[verus_verify]
#[derive(Debug)]
pub struct Installation {
    pub(crate) total: u32,
    pub(crate) installed: u32,
}

#[verus_verify]
impl Installation {
    #[verus_spec(r =>
        ensures
            r.is_some() == (0 < total <= limit),
            r matches Some(plan) ==> plan.total() == total && plan.prefix() == 0
                && plan.ordered(Seq::new(total as nat, |i: int| false)),
    )]
    pub fn new(total: u32, limit: u32) -> Option<Self> {
        if total == 0 || total > limit {
            return None;
        }
        Some(Self {
            total,
            installed: 0,
        })
    }

    #[verus_spec(r => ensures r == self.prefix())]
    pub fn installed(&self) -> u32 {
        self.installed
    }

    #[verus_spec(r =>
        ensures
            r.is_none() == (self.prefix() == self.total()),
            r.is_none() ==> forall|slots: Seq<bool>| #[trigger] self.ordered(slots)
                ==> forall|i: int| 0 <= i < self.total() ==> #[trigger] slots[i],
            r matches Some(i) ==> i == self.prefix() && i < self.total(),
    )]
    pub fn next_index(&self) -> Option<u32> {
        proof! {
            use_type_invariant(self);
        }
        if self.installed == self.total {
            None
        } else {
            Some(self.installed)
        }
    }

    #[verus_spec(r =>
        ensures
            r == (index == old(self).prefix() && index < old(self).total() && old(slot).is_none()),
            r ==> final(self).prefix() == index + 1 && final(self).total() == old(self).total()
                && *final(slot) == Some(value),
            r ==> forall|slots: Seq<bool>| #[trigger] old(self).ordered(slots)
                ==> final(self).ordered(slots.update(index as int, final(slot).is_some())),
            !r ==> *final(self) == *old(self) && *final(slot) == *old(slot),
    )]
    #[must_use]
    pub fn install<T>(&mut self, index: u32, slot: &mut Option<T>, value: T) -> bool {
        if index != self.installed || index >= self.total || slot.is_some() {
            return false;
        }
        *slot = Some(value);
        self.installed = index + 1;
        proof! {
            crate::proof::lemma_install_extends_prefix(*old(self), *self);
        }
        true
    }
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Barrier {
    Gathering(u32),
    Frozen(u32),
}

#[verus_verify]
impl Barrier {
    #[verus_spec(r =>
        ensures r == (self is Gathering),
    )]
    pub fn admits(self) -> bool {
        matches!(self, Self::Gathering(_))
    }

    #[verus_spec(r =>
        ensures
            match self {
                Self::Gathering(n) if n < u32::MAX =>
                    r == Some(Self::Gathering((n + 1) as u32)),
                _ => r is None,
            },
    )]
    pub fn arrive(self) -> Option<Self> {
        match self {
            Self::Gathering(n) if n < u32::MAX => Some(Self::Gathering(n + 1)),
            _ => None,
        }
    }

    #[verus_spec(r =>
        ensures
            match r {
                Some(Self::Frozen(n)) => self == Self::Gathering(n)
                    && crate::proof::all_threads_parked(budget, spawns, n),
                Some(_) => false,
                None => match self {
                    Self::Frozen(_) => true,
                    Self::Gathering(n) => !crate::proof::all_threads_parked(budget, spawns, n),
                },
            },
    )]
    pub fn freeze(self, budget: Budgets, spawns: u32) -> Option<Self> {
        let Self::Gathering(n) = self else {
            return None;
        };
        let limits = budget.limits();
        if n == 0
            || spawns != 0
            || budget.descendants() != limits.descendants
            || n != limits.threads - budget.threads()
        {
            return None;
        }
        Some(Self::Frozen(n))
    }

    #[verus_spec(r =>
        ensures
            match r {
                Some(n) => self == Self::Frozen(n),
                None => self is Gathering,
            },
    )]
    pub fn frozen(self) -> Option<u32> {
        match self {
            Self::Frozen(n) => Some(n),
            Self::Gathering(_) => None,
        }
    }
}
