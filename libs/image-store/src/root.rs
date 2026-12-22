use bedrock_sha256::digest;
use store_publication::{
    Action, CHECKSUM, Commit, Draft, FIRST_BLOCK, Head, Initial, MAGIC, Recovery, Reference,
    Selection,
};

use crate::{Block, Digest, Error, Medium, Owner};

#[derive(Clone, Copy, Debug)]
pub(super) struct Root {
    head: Head,
    index_hash: Digest,
    seal: Digest,
}

impl Root {
    pub(super) const fn owner(self) -> Owner {
        self.head.header().owner
    }

    pub(super) const fn tail(self) -> u64 {
        self.head.header().tail
    }

    pub(super) const fn index(self) -> Reference {
        Reference {
            block: self.head.header().index,
            hash: self.index_hash,
        }
    }

    pub(super) fn check_owner(self, owner: Owner) -> Result<(), Error> {
        if self.owner() != owner {
            return Err(Error::WrongOwner);
        }
        Ok(())
    }

    pub(super) fn recover(
        medium: &mut impl Medium,
        scratch: &mut Block,
        claim: Option<Owner>,
    ) -> Result<Self, Error> {
        if medium.blocks() <= FIRST_BLOCK {
            return Err(Error::Capacity);
        }
        // Stabilize a root whose write may have completed before the caller lost its answer.
        medium.flush()?;
        Self::read(medium, scratch, claim)
    }

    pub(super) fn read(
        medium: &mut impl Medium,
        scratch: &mut Block,
        claim: Option<Owner>,
    ) -> Result<Self, Error> {
        let blocks = medium.blocks();
        if blocks <= FIRST_BLOCK {
            return Err(Error::Capacity);
        }
        medium.read_ahead(0, 1, scratch)?;
        let even = Recovery::even(scratch, digest(&scratch[..CHECKSUM]), blocks)
            .map_err(|_| Error::Corrupt)?;
        medium.read(1, scratch)?;
        let selected = even
            .odd(scratch, digest(&scratch[..CHECKSUM]))
            .map_err(|_| Error::Corrupt)?;
        let fragment = match selected {
            Selection::Current {
                head,
                index_hash,
                seal,
            } => {
                return Ok(Self {
                    head,
                    index_hash,
                    seal,
                });
            }
            Selection::Initial(fragment) => fragment,
        };
        let Some(owner) = claim else {
            return Err(if fragment.blank() {
                Error::Unclaimed
            } else {
                Error::Corrupt
            });
        };
        let initial = Pending {
            commit: Commit::initial(owner),
            parent: [0; 32],
            index_hash: [0; 32],
        };
        initial.publish(medium, scratch, Some(&fragment))
    }

    pub(super) fn writable(
        self,
        medium: &mut impl Medium,
        scratch: &mut Block,
    ) -> Result<Self, Error> {
        if self.head.needs_retirement() {
            self.reset(medium, scratch, self.owner())
        } else {
            Ok(self)
        }
    }

    pub(super) fn draft(self, blocks: u64) -> Result<Draft, Error> {
        Draft::new(self.head, self.index(), blocks).ok_or(Error::Capacity)
    }

    pub(super) fn reset(
        self,
        medium: &mut impl Medium,
        scratch: &mut Block,
        owner: Owner,
    ) -> Result<Self, Error> {
        self.successor(owner, FIRST_BLOCK, Reference::EMPTY)?
            .publish(medium, scratch, None)
    }

    pub(super) fn publish(
        self,
        medium: &mut impl Medium,
        scratch: &mut Block,
        tail: u64,
        index: Reference,
    ) -> Result<Self, Error> {
        self.successor(self.owner(), tail, index)?
            .publish(medium, scratch, None)
    }

    fn successor(self, owner: Owner, tail: u64, index: Reference) -> Result<Pending, Error> {
        Ok(Pending {
            commit: self
                .head
                .successor(owner, tail, index.block)
                .ok_or(Error::Capacity)?,
            parent: self.seal,
            index_hash: index.hash,
        })
    }
}

fn put_number(into: &mut [u8], number: u64) {
    into[..8].copy_from_slice(&number.to_le_bytes());
}

struct Pending {
    commit: Commit,
    parent: Digest,
    index_hash: Digest,
}

impl Pending {
    fn encode(&self, blocks: u64, scratch: &mut Block) -> Digest {
        let header = self.commit.header();
        scratch.fill(0);
        scratch[..8].copy_from_slice(&MAGIC);
        put_number(&mut scratch[8..], header.generation);
        put_number(&mut scratch[16..], blocks);
        put_number(&mut scratch[24..], header.tail);
        scratch[32..64].copy_from_slice(&header.owner);
        scratch[64..96].copy_from_slice(&self.parent);
        put_number(&mut scratch[96..], header.index);
        scratch[104..136].copy_from_slice(&self.index_hash);
        let seal = digest(&scratch[..CHECKSUM]);
        scratch[CHECKSUM..].copy_from_slice(&seal);
        seal
    }

    fn publish(
        self,
        medium: &mut impl Medium,
        scratch: &mut Block,
        initial: Option<&Initial>,
    ) -> Result<Root, Error> {
        let seal = self.encode(medium.blocks(), scratch);
        if let Some(fragment) = initial
            && !fragment.matches(scratch)
        {
            return Err(Error::Corrupt);
        }
        let mut commit = self.commit;
        loop {
            commit = match commit.action() {
                Action::Flush(next) => {
                    medium.flush()?;
                    next
                }
                Action::Write(slot, next) => {
                    medium.write(slot, scratch)?;
                    next
                }
                Action::Acknowledge(head) => {
                    return Ok(Root {
                        head,
                        index_hash: self.index_hash,
                        seal,
                    });
                }
            };
        }
    }
}
