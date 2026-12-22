#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_verify};

use crate::block::{Block, Blocks, Digest, Error, Reference};
use crate::index::{self, Key, Value};
use crate::manifest::{Builder, Layout};
use crate::{Allocation, BLOCK_BYTES, Head};

// The blocks one publication adds behind a durable root, and the index that will name them.
#[verus_verify]
#[derive(Debug)]
pub struct Draft {
    allocation: Allocation,
    index: Reference,
}

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Stored {
    Sparse,
    Reused,
    Written,
}

verus! {

impl Draft {
    pub fn new(head: Head, index: Reference, blocks: u64) -> Option<Self> {
        Some(Self { allocation: head.allocate(blocks)?, index })
    }

    pub const fn tail(&self) -> u64 {
        self.allocation.tail()
    }

    pub fn find<B: Blocks>(&self, blocks: &mut B, key: Key, page: &mut Block) -> (r: Result<
        Option<Value>,
        Error,
    >)
        ensures
            old(blocks).known().subset_of(final(blocks).known()),
            r matches Ok(Some(value)) ==> value.reference.view().settled(final(blocks).known()),
    {
        index::find(blocks, self.index, self.allocation.tail(), key, page)
    }

    pub fn manifest(&mut self, layout: Layout) -> (r: Option<Builder>)
        ensures
            r matches Some(builder) ==> {
                &&& forall|known| builder.wf(known)
                &&& builder.recorded() == 0
                &&& builder.plan() == layout
            },
    {
        let start = self.allocation.take(layout.blocks())?;
        Builder::new(layout, start)
    }

    fn insert<B: Blocks>(
        &mut self,
        blocks: &mut B,
        key: Key,
        value: Value,
        page: &mut Block,
        extra: &mut Block,
    ) -> (r: Result<(), Error>)
        requires
            value.reference.view().settled(old(blocks).known()),
        ensures
            old(blocks).known().subset_of(final(blocks).known()),
            r is Ok ==> final(blocks).known().contains(final(self).index.view()),
    {
        self.index =
            index::insert(blocks, self.index, &mut self.allocation, (key, value), page, extra)?;
        Ok(())
    }

    // Stores the image's next chunk unless the store has it, and then records it in the manifest.
    pub fn record<B: Blocks>(
        &mut self,
        blocks: &mut B,
        builder: &mut Builder,
        data: &mut Block,
        page: &mut Block,
    ) -> (r: Result<Stored, Error>)
        requires
            old(builder).wf(old(blocks).known()),
        ensures
            old(blocks).known().subset_of(final(blocks).known()),
            final(builder).plan() == old(builder).plan(),
            final(builder).first() == old(builder).first(),
            r is Ok ==> {
                &&& final(builder).wf(final(blocks).known())
                &&& final(builder).recorded() == old(builder).recorded() + 1
            },
    {
        let ghost known = blocks.known();
        let (reference, stored) = self.store(blocks, data, page)?;
        proof {
            builder.lemma_known_grows(known, blocks.known());
        }
        builder.record(blocks, reference, page)?;
        Ok(stored)
    }

    fn store<B: Blocks>(&mut self, blocks: &mut B, data: &mut Block, page: &mut Block) -> (r:
        Result<(Reference, Stored), Error>)
        ensures
            old(blocks).known().subset_of(final(blocks).known()),
            r matches Ok((reference, _)) ==> reference.view().settled(final(blocks).known()),
    {
        if *data == [0; BLOCK_BYTES] {
            return Ok((Reference::EMPTY, Stored::Sparse));
        }
        let hash = blocks.digest(data);
        let key = Key::chunk(hash);
        let found = self.find(blocks, key, page)?;
        if let Some(old) = found {
            if old.len != 0 || old.reference.hash != hash || !old.reference.present(self.tail()) {
                return Err(Error::Corrupt);
            }
            blocks.read(old.reference.block, page)?;
            if *page != *data {
                return Err(Error::Corrupt);
            }
            return Ok((old.reference, Stored::Reused));
        }
        let block = self.allocation.take(1).ok_or(Error::Capacity)?;
        let reference = Reference { block, hash };
        blocks.write(block, data)?;
        self.insert(blocks, key, Value { reference, len: 0 }, page, data)?;
        Ok((reference, Stored::Written))
    }

    // Names a whole manifest in the index. The root may then name the tail and index this returns.
    pub fn finish<B: Blocks>(
        mut self,
        blocks: &mut B,
        builder: &Builder,
        digest: Digest,
        len: u64,
        page: &mut Block,
        extra: &mut Block,
    ) -> (r: Result<(u64, Reference), Error>)
        requires
            builder.wf(old(blocks).known()),
        ensures
            r matches Ok((_, index)) ==> {
                &&& final(blocks).known().contains(index.view())
                &&& builder.recorded() == builder.plan().image_chunks()
            },
    {
        let reference = builder.root().ok_or(Error::DigestMismatch)?;
        self.insert(blocks, Key::image(digest), Value { reference, len }, page, extra)?;
        Ok((self.allocation.tail(), self.index))
    }
}

} // verus!
