use bedrock_sha256::digest;
use store_publication::{Action, Allocation, Commit, Head, Header};

use crate::{
    BLOCK_BYTES, Block, Digest, Error, FIRST_BLOCK, Medium, Owner, Reference, number, put_number,
};

const MAGIC: &[u8; 8] = b"WZIMG001";
const CHECKSUM: usize = BLOCK_BYTES - 32;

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
        medium.read(0, scratch)?;
        let blank_even = *scratch == [0; BLOCK_BYTES];
        let even = Record::decode(scratch, 0, blocks)?;
        medium.read(1, scratch)?;
        let odd = Record::decode(scratch, 1, blocks)?;
        match (even, odd) {
            (Some(a), Some(b)) if a.header.generation > b.header.generation => a.select(Some(b)),
            (Some(a), Some(b)) => b.select(Some(a)),
            (Some(root), None) | (None, Some(root)) => root.select(None),
            (None, None) if blank_even => {
                if let Some(owner) = claim {
                    let initial = Pending {
                        commit: Commit::initial(owner),
                        parent: [0; 32],
                        index_hash: [0; 32],
                    };
                    if !initial.can_initialize(blocks, scratch) {
                        return Err(Error::Corrupt);
                    }
                    initial.publish(medium, scratch)
                } else if *scratch == [0; BLOCK_BYTES] {
                    Err(Error::Unclaimed)
                } else {
                    Err(Error::Corrupt)
                }
            }
            _ => Err(Error::Corrupt),
        }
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

    pub(super) fn allocate(self, blocks: u64) -> Result<Allocation, Error> {
        self.head.allocate(blocks).ok_or(Error::Capacity)
    }

    pub(super) fn reset(
        self,
        medium: &mut impl Medium,
        scratch: &mut Block,
        owner: Owner,
    ) -> Result<Self, Error> {
        self.successor(owner, FIRST_BLOCK, Reference::EMPTY)?
            .publish(medium, scratch)
    }

    pub(super) fn publish(
        self,
        medium: &mut impl Medium,
        scratch: &mut Block,
        tail: u64,
        index: Reference,
    ) -> Result<Self, Error> {
        self.successor(self.owner(), tail, index)?
            .publish(medium, scratch)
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

struct Pending {
    commit: Commit,
    parent: Digest,
    index_hash: Digest,
}

impl Pending {
    // On blank media only the first and last sectors of the initial root contain data.
    fn can_initialize(&self, blocks: u64, scratch: &mut Block) -> bool {
        if scratch[64..CHECKSUM].iter().any(|&byte| byte != 0) {
            return false;
        }
        let mut header = [0; 64];
        header.copy_from_slice(&scratch[..64]);
        let mut seal = [0; 32];
        seal.copy_from_slice(&scratch[CHECKSUM..]);
        if header == [0; 64] && seal == [0; 32] {
            return true;
        }
        let expected = self.encode(blocks, scratch);
        (header == scratch[..64] && seal == [0; 32]) || (header == [0; 64] && seal == expected)
    }

    fn encode(&self, blocks: u64, scratch: &mut Block) -> Digest {
        let header = self.commit.header();
        scratch.fill(0);
        scratch[..8].copy_from_slice(MAGIC);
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

    fn publish(self, medium: &mut impl Medium, scratch: &mut Block) -> Result<Root, Error> {
        let seal = self.encode(medium.blocks(), scratch);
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

struct Record {
    header: Header,
    parent: Digest,
    index_hash: Digest,
    seal: Digest,
}

impl Record {
    fn select(self, previous: Option<Self>) -> Result<Root, Error> {
        if let Some(old) = &previous
            && self.parent != old.seal
        {
            return Err(Error::Corrupt);
        }
        let head = self
            .header
            .recover(previous.map(|old| old.header))
            .ok_or(Error::Corrupt)?;
        Ok(Root {
            head,
            index_hash: self.index_hash,
            seal: self.seal,
        })
    }

    fn decode(scratch: &Block, slot: u64, blocks: u64) -> Result<Option<Self>, Error> {
        let seal = digest(&scratch[..CHECKSUM]);
        if scratch[CHECKSUM..] != seal {
            return Ok(None);
        }
        let generation = number(&scratch[8..]);
        let extent = number(&scratch[16..]);
        let tail = number(&scratch[24..]);
        let index = Reference::decode(&scratch[96..136]);
        if &scratch[..8] != MAGIC
            || generation % 2 != slot
            || extent != blocks
            || tail > extent
            || (index.block == 0 && index.hash != [0; 32])
            || scratch[136..CHECKSUM].iter().any(|&byte| byte != 0)
        {
            return Err(Error::Corrupt);
        }
        let mut owner = [0; 32];
        owner.copy_from_slice(&scratch[32..64]);
        let mut parent = [0; 32];
        parent.copy_from_slice(&scratch[64..96]);
        if generation == 1 && parent != [0; 32] {
            return Err(Error::Corrupt);
        }
        Ok(Some(Self {
            header: Header {
                generation,
                owner,
                tail,
                index: index.block,
            },
            parent,
            index_hash: index.hash,
            seal,
        }))
    }
}
