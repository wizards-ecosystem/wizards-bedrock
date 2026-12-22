#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

mod allocation;
mod block;
mod draft;
// The crate's only unverified code: Verus cannot check formatting.
#[cfg_attr(verus_only, verifier::external)]
mod fmt;
pub mod index;
pub mod manifest;
pub mod proof;
mod recovery;
mod stream;

pub use allocation::Allocation;
pub use block::{Block, Blocks, Digest, Error, Reference};
#[cfg(verus_only)]
pub use block::{Name, name_at, named, names_settled, number_at, splice};
pub use draft::{Draft, Stored};
pub use recovery::{CHECKSUM, Corrupt, Initial, MAGIC, Recovery, Selection};
pub use stream::{Chunk, Stream};

#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus_spec, verus_verify};

#[verus_verify]
pub const FIRST_BLOCK: u64 = 2;

#[verus_verify]
pub const BLOCK_BYTES: usize = 4096;

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header {
    pub generation: u64,
    pub owner: [u8; 32],
    pub tail: u64,
    pub index: u64,
}

#[verus_verify]
impl Header {
    #[verus_spec(r => ensures r == proof::valid(self))]
    fn valid(self) -> bool {
        self.generation != 0
            && (self.tail == FIRST_BLOCK && self.index == 0
                || self.generation > 1 && FIRST_BLOCK <= self.index && self.index < self.tail)
    }

    #[verus_spec(r => ensures
        r.is_some() == proof::recoverable(self, previous),
        r matches Some(head) ==> proof::selected(head, self, previous),
    )]
    fn recover(self, previous: Option<Self>) -> Option<Head> {
        if !self.valid() {
            return None;
        }
        let retire = if let Some(old) = previous {
            if !old.valid() || old.generation.checked_add(1) != Some(self.generation) {
                return None;
            }
            if self.owner == old.owner {
                if (self.tail != FIRST_BLOCK || old.tail != FIRST_BLOCK) && self.index < old.tail {
                    return None;
                }
                false
            } else {
                if self.tail != FIRST_BLOCK {
                    return None;
                }
                true
            }
        } else {
            self.generation > 1 && self.tail == FIRST_BLOCK
        };
        Some(Head {
            header: self,
            retire,
        })
    }
}

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Head {
    header: Header,
    retire: bool,
}

#[verus_verify]
impl Head {
    #[verus_spec(r => ensures r == proof::header(self))]
    pub const fn header(self) -> Header {
        self.header
    }

    #[verus_spec(r => ensures r == proof::retiring(self))]
    pub const fn needs_retirement(self) -> bool {
        self.retire
    }

    #[verus_spec(r => ensures
        r.is_some() == proof::can_publish(self, owner, tail, index),
        r matches Some(commit) ==> proof::begins_successor(commit, self, owner, tail, index),
    )]
    pub fn successor(self, owner: [u8; 32], tail: u64, index: u64) -> Option<Commit> {
        if self.retire && tail != FIRST_BLOCK {
            return None;
        }
        let header = Header {
            generation: self.header.generation.checked_add(1)?,
            owner,
            tail,
            index,
        };
        Some(Commit {
            head: header.recover(Some(self.header))?,
            stage: Stage::Data,
        })
    }
}

#[verus_verify]
#[derive(Debug)]
enum Stage {
    Data,
    Write,
    Root,
    Durable,
}

#[verus_verify]
#[derive(Debug)]
pub struct Commit {
    head: Head,
    stage: Stage,
}

#[verus_verify]
#[derive(Debug)]
pub enum Action {
    Flush(Commit),
    Write(u64, Commit),
    Acknowledge(Head),
}

#[verus_verify]
impl Commit {
    #[verus_spec(r => ensures proof::begins_initial(r, owner))]
    pub const fn initial(owner: [u8; 32]) -> Self {
        Self {
            head: Head {
                header: Header {
                    generation: 1,
                    owner,
                    tail: FIRST_BLOCK,
                    index: 0,
                },
                retire: false,
            },
            stage: Stage::Data,
        }
    }

    #[verus_spec(r => ensures r == proof::proposed(*self))]
    pub const fn header(&self) -> Header {
        self.head.header
    }

    #[must_use]
    #[verus_spec(r => ensures proof::publication_order(self, r))]
    pub fn action(self) -> Action {
        let head = self.head;
        match self.stage {
            Stage::Data => Action::Flush(Self {
                head,
                stage: Stage::Write,
            }),
            Stage::Write => Action::Write(
                head.header.generation % 2,
                Self {
                    head,
                    stage: Stage::Root,
                },
            ),
            Stage::Root => Action::Flush(Self {
                head,
                stage: Stage::Durable,
            }),
            Stage::Durable => Action::Acknowledge(head),
        }
    }
}

#[must_use]
#[verus_spec(r => ensures
    r == proof::sparse(block, hash),
    r ==> forall|i: int| 0 <= i < BLOCK_BYTES ==> #[trigger] final(data)@[i] == 0,
    !r ==> *final(data) == *old(data),
)]
pub fn read_sparse(block: u64, hash: [u8; 32], data: &mut [u8; BLOCK_BYTES]) -> bool {
    if block == 0 && hash == [0; 32] {
        *data = [0; BLOCK_BYTES];
        true
    } else {
        false
    }
}
