use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::prelude::*;

use crate::Read;
#[cfg(verus_only)]
use crate::{Lookup, Resolution};

verus! {

pub open(crate) spec fn lookup_digest<S>(request: Lookup<S>) -> [u8; 32] {
    request.digest
}

pub open(crate) spec fn slot<S>(request: Lookup<S>) -> S {
    request.reservation
}

pub open spec fn resolution<S, E>(
    lookup: Lookup<S>,
    result: Result<u64, E>,
    action: Resolution<S, E>,
) -> bool {
    match action {
        Resolution::Install { reservation, digest } => {
            &&& result is Ok
            &&& reservation == slot(lookup)
            &&& digest == lookup_digest(lookup)
        },
        Resolution::Release { reservation, error } => {
            &&& result == Err(error)
            &&& reservation == slot(lookup)
        },
    }
}

impl<const N: usize> Read<N> {
    #[verifier::type_invariant]
    pub(crate) open spec fn bounded(self) -> bool {
        self.wanted <= N
    }
}

pub open(crate) spec fn source<const N: usize>(read: Read<N>) -> ([u8; 32], u64) {
    (read.digest, read.offset)
}

pub open(crate) spec fn destination<const N: usize>(read: Read<N>) -> usize {
    read.at
}

pub open(crate) spec fn wanted<const N: usize>(read: Read<N>) -> int {
    read.wanted as int
}

pub open spec fn admitted<const N: usize>(
    read: Read<N>,
    digest: [u8; 32],
    offset: u64,
    buffer: (usize, usize),
) -> bool {
    &&& source(read) == (digest, offset)
    &&& destination(read) == buffer.0
    &&& wanted(read) == if buffer.1 < N { buffer.1 as int } else { N as int }
}

pub open spec fn fits<const N: usize>(read: Read<N>, count: usize) -> bool {
    count <= wanted(read) && destination(read) + count <= usize::MAX
}

pub proof fn lemma_confined<const N: usize>(
    read: Read<N>,
    digest: [u8; 32],
    offset: u64,
    buffer: (usize, usize),
    count: usize,
    capacity: usize,
)
    requires
        admitted(read, digest, offset, buffer),
        buffer.0 + buffer.1 <= capacity,
        fits(read, count),
    ensures
        source(read) == (digest, offset),
        count <= N,
        buffer.0 == destination(read),
        destination(read) + count <= buffer.0 + buffer.1 <= capacity,
{
}

}
