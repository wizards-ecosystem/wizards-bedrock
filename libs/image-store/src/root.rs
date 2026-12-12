use bedrock_sha256::digest;

use crate::{
    BLOCK_BYTES, Block, Digest, Error, FIRST_BLOCK, Medium, Owner, Reference, number, put_number,
};

const MAGIC: &[u8; 8] = b"WZIMG001";
const CHECKSUM: usize = BLOCK_BYTES - 32;

#[derive(Clone, Copy, Debug)]
pub(super) struct Root {
    generation: u64,
    parent: Digest,
    owner: Owner,
    tail: u64,
    index: Reference,
    seal: Digest,
    retire_previous: bool,
}

impl Root {
    const fn initial(owner: Owner) -> Self {
        Self {
            generation: 1,
            parent: [0; 32],
            owner,
            tail: FIRST_BLOCK,
            index: Reference::EMPTY,
            seal: [0; 32],
            retire_previous: false,
        }
    }

    pub(super) fn successor(
        self,
        owner: Owner,
        tail: u64,
        index: Reference,
    ) -> Result<Self, Error> {
        Ok(Self {
            generation: self.generation.checked_add(1).ok_or(Error::Capacity)?,
            parent: self.seal,
            retire_previous: owner != self.owner,
            owner,
            tail,
            index,
            seal: [0; 32],
        })
    }

    pub(super) const fn owner(self) -> Owner {
        self.owner
    }

    pub(super) const fn tail(self) -> u64 {
        self.tail
    }

    pub(super) const fn index(self) -> Reference {
        self.index
    }

    pub(super) fn check_owner(self, owner: Owner) -> Result<(), Error> {
        if self.owner != owner {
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
        let even = Self::decode(scratch, 0, blocks)?;
        medium.read(1, scratch)?;
        let odd = Self::decode(scratch, 1, blocks)?;
        match (even, odd) {
            (Some(even), Some(odd)) if even.follows(odd) => even.after(odd),
            (Some(even), Some(odd)) if odd.follows(even) => odd.after(even),
            (Some(mut root), None) | (None, Some(mut root)) => {
                root.retire_previous = root.generation > 1 && root.tail == FIRST_BLOCK;
                Ok(root)
            }
            (None, None) if blank_even => {
                if let Some(owner) = claim {
                    let initial = Self::initial(owner);
                    if !initial.can_initialize(blocks, scratch) {
                        return Err(Error::Corrupt);
                    }
                    initial.commit(medium, scratch)
                } else if *scratch == [0; BLOCK_BYTES] {
                    Err(Error::Unclaimed)
                } else {
                    Err(Error::Corrupt)
                }
            }
            _ => Err(Error::Corrupt),
        }
    }

    fn after(mut self, old: Self) -> Result<Self, Error> {
        if self.owner != old.owner {
            if self.tail != FIRST_BLOCK {
                return Err(Error::Corrupt);
            }
            self.retire_previous = true;
        } else if (self.tail != FIRST_BLOCK || old.tail != FIRST_BLOCK)
            && (self.tail <= old.tail || self.index.block < old.tail)
        {
            return Err(Error::Corrupt);
        }
        Ok(self)
    }

    pub(super) fn writable(
        self,
        medium: &mut impl Medium,
        scratch: &mut Block,
    ) -> Result<Self, Error> {
        if !self.retire_previous {
            return Ok(self);
        }
        self.successor(self.owner, FIRST_BLOCK, Reference::EMPTY)?
            .commit(medium, scratch)
    }

    fn follows(self, old: Self) -> bool {
        old.generation.checked_add(1) == Some(self.generation) && self.parent == old.seal
    }

    // On blank media only the first and last sectors of the initial root contain data.
    fn can_initialize(mut self, blocks: u64, scratch: &mut Block) -> bool {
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
        self.encode(blocks, scratch);
        (header == scratch[..64] && seal == [0; 32]) || (header == [0; 64] && seal == self.seal)
    }

    fn encode(&mut self, blocks: u64, scratch: &mut Block) {
        scratch.fill(0);
        scratch[..8].copy_from_slice(MAGIC);
        put_number(&mut scratch[8..], self.generation);
        put_number(&mut scratch[16..], blocks);
        put_number(&mut scratch[24..], self.tail);
        scratch[32..64].copy_from_slice(&self.owner);
        scratch[64..96].copy_from_slice(&self.parent);
        self.index.encode(&mut scratch[96..136]);
        self.seal = digest(&scratch[..CHECKSUM]);
        scratch[CHECKSUM..].copy_from_slice(&self.seal);
    }

    pub(super) fn commit(
        mut self,
        medium: &mut impl Medium,
        scratch: &mut Block,
    ) -> Result<Self, Error> {
        self.encode(medium.blocks(), scratch);
        medium.flush()?;
        medium.write(self.generation % 2, scratch)?;
        medium.flush()?;
        Ok(self)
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
            || generation == 0
            || generation % 2 != slot
            || extent != blocks
            || !(FIRST_BLOCK..=extent).contains(&tail)
            || !index.optional(tail)
            || (index == Reference::EMPTY) != (tail == FIRST_BLOCK)
            || scratch[136..CHECKSUM].iter().any(|&byte| byte != 0)
        {
            return Err(Error::Corrupt);
        }
        let mut owner = [0; 32];
        owner.copy_from_slice(&scratch[32..64]);
        let mut parent = [0; 32];
        parent.copy_from_slice(&scratch[64..96]);
        if generation == 1 && (parent != [0; 32] || index != Reference::EMPTY) {
            return Err(Error::Corrupt);
        }
        Ok(Some(Self {
            generation,
            parent,
            owner,
            tail,
            index,
            seal,
            retire_previous: false,
        }))
    }
}
