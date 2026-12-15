#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus_spec, verus_verify};

use crate::Budgets;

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
