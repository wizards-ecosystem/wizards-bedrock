#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod archive;
mod budgets;
pub mod clock;
mod creation;
mod descendants;
// The crate's only unverified code: Verus cannot check formatting.
#[cfg_attr(verus_only, verifier::external)]
mod fmt;
mod freeze;
mod path;
mod process;
pub mod proof;
mod state;
mod teardown;
#[cfg(test)]
mod tests;

#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

pub use budgets::{Budget, BudgetRefusal, Budgets, Limits};
pub use clock::Epoch;
pub use creation::{Creation, CreationEvent, CreationRefusal, CreationStep};
pub use descendants::{DescendantRefusal, Descendants};
pub use freeze::{Barrier, Installation};
pub use path::{MAX_DEPTH, Path, TooDeep};
pub use process::{ProcessState, Status};
pub use state::{Admission, Reclaimed, WorldEvent, WorldState};
pub use teardown::{ProcessStep, Progress, WorldStep};

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct NodeRef {
    pub node: u32,
    pub generation: u32,
}

#[verus_verify]
const UNUSED: NodeRef = NodeRef {
    node: 0,
    generation: 0,
};

#[verus_verify]
impl NodeRef {
    #[verus_spec(r =>
        ensures
            r.is_some() == (0 < self.node < 0x8000_0000),
            r matches Some(id) ==> id == proof::clone_identity(self) && 0 < id <= i64::MAX
                && id >> 63u64 == 0,
    )]
    pub fn clone_identity(self) -> Option<u64> {
        if self.node == 0 || self.node >= 0x8000_0000 {
            return None;
        }
        let id = u64::from(self.node) * 0x1_0000_0000 + u64::from(self.generation);
        proof! {
            proof::lemma_clone_identity_excludes_failure(id);
        }
        Some(id)
    }

    #[verus_spec(r =>
        ensures
            r == (self == other),
    )]
    const fn same(self, other: Self) -> bool {
        self.node == other.node && self.generation == other.generation
    }
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Unexpected;
