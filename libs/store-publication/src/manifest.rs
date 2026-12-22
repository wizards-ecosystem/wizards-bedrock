#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_verify};

use crate::BLOCK_BYTES;
use crate::block::{Block, Blocks, Error, HEADER, Reference, has_magic, head, write_page};
#[cfg(verus_only)]
use crate::block::{Name, name_at, named, names_settled};

#[verus_verify]
pub const FANOUT: u64 = 102;
#[verus_verify]
pub const MAX_LEVELS: usize = 9;
#[verus_verify]
pub const MAX_IMAGE_BYTES: u64 = u64::MAX / 8;
#[verus_verify]
const ENTRY_BYTES: usize = 40;

// The places of an image's manifest pages, from the leaves to the root.
#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    len: u64,
    chunks: u64,
    offsets: [u64; MAX_LEVELS],
    levels: usize,
    blocks: u64,
}

#[verus_verify]
#[derive(Debug)]
pub struct Builder {
    layout: Layout,
    start: u64,
    next: u64,
    leaf: Block,
    frontier: [Reference; MAX_LEVELS],
    root: Option<Reference>,
}

verus! {

pub const MAGIC: [u8; 8] = *b"WZMNF001";

pub open spec fn pages(entries: int) -> int {
    (entries + 101) / 102
}

// No level of the largest image has more entries than this.
spec fn most(level: nat) -> int
    decreases level,
{
    if level == 0 { 0x2_0000_0000_0000 } else { pages(most((level - 1) as nat)) }
}

spec fn offset_in(offsets: Seq<u64>, levels: int, blocks: u64, level: int) -> int {
    if level < levels { offsets[level] as int } else { blocks as int }
}

spec fn width_in(offsets: Seq<u64>, levels: int, blocks: u64, level: int) -> int {
    offset_in(offsets, levels, blocks, level + 1) - offset_in(offsets, levels, blocks, level)
}

// A level holds just the pages that the level below it needs.
spec fn level_laid(offsets: Seq<u64>, levels: int, blocks: u64, chunks: int, level: int) -> bool {
    &&& width_in(offsets, levels, blocks, level) > 0
    &&& width_in(offsets, levels, blocks, level) == pages(if level == 0 {
        chunks
    } else {
        width_in(offsets, levels, blocks, level - 1)
    })
}

spec fn laid(offsets: Seq<u64>, levels: int, blocks: u64, chunks: int) -> bool {
    &&& offset_in(offsets, levels, blocks, 0) == 0
    &&& forall|level: int| 0 <= level < levels
        ==> #[trigger] level_laid(offsets, levels, blocks, chunks, level)
}

proof fn lemma_laid(offsets: Seq<u64>, levels: int, blocks: u64, chunks: int, next: u64)
    requires
        laid(offsets, levels, blocks, chunks),
        0 <= levels < offsets.len(),
        next > blocks,
        next - blocks == pages(if levels == 0 {
            chunks
        } else {
            width_in(offsets, levels, blocks, levels - 1)
        }),
    ensures
        laid(offsets.update(levels, blocks), levels + 1, next, chunks),
        width_in(offsets.update(levels, blocks), levels + 1, next, levels) == next - blocks,
{
    let after = offsets.update(levels, blocks);
    assert forall|level: int| 0 <= level < levels + 1 implies #[trigger] level_laid(
        after, levels + 1, next, chunks, level,
    ) by {
        if level < levels {
            assert(level_laid(offsets, levels, blocks, chunks, level));
        }
    }
}

impl Layout {
    pub closed spec fn image_chunks(self) -> int {
        self.chunks as int
    }

    pub closed spec fn height(self) -> int {
        self.levels as int
    }

    pub closed spec fn extent(self) -> int {
        self.blocks as int
    }

    pub closed spec fn offset(self, level: int) -> int {
        offset_in(self.offsets@, self.levels as int, self.blocks, level)
    }

    // How many pages a level has.
    pub open spec fn width(self, level: int) -> int {
        self.offset(level + 1) - self.offset(level)
    }

    // How many entries the pages of a level hold between them.
    pub open spec fn below(self, level: int) -> int {
        if level == 0 { self.image_chunks() } else { self.width(level - 1) }
    }

    pub open spec fn has_page(self, level: int, ordinal: int) -> bool {
        0 <= level < self.height() && 0 <= ordinal < self.width(level)
    }

    pub open spec fn page_at(self, start: int, level: int, ordinal: int) -> int {
        start + self.offset(level) + ordinal
    }

    #[verifier::type_invariant]
    spec fn wf(self) -> bool {
        &&& self.levels <= 8
        &&& laid(self.offsets@, self.levels as int, self.blocks, self.chunks as int)
        &&& (self.levels == 0) == (self.chunks == 0)
        &&& self.levels > 0 ==> self.width(self.levels - 1) == 1
    }

    proof fn lemma_width(self, level: int)
        requires
            self.wf(),
            0 <= level < self.levels,
        ensures
            self.width(level) == pages(self.below(level)),
            self.width(level) > 0,
    {
        assert(level_laid(
            self.offsets@, self.levels as int, self.blocks, self.chunks as int, level,
        ));
    }

    proof fn lemma_offsets(self, low: int, high: int)
        requires
            self.wf(),
            0 <= low <= high <= self.levels,
        ensures
            self.offset(low) <= self.offset(high),
            low < high ==> self.offset(low) + self.width(low) <= self.offset(high),
        decreases high - low,
    {
        if low < high {
            self.lemma_offsets(low, high - 1);
            self.lemma_width(high - 1);
        }
    }

    pub proof fn lemma_pages_are_distinct(
        tracked &self,
        start: int,
        level: int,
        ordinal: int,
        other_level: int,
        other: int,
    )
        requires
            self.has_page(level, ordinal),
            self.has_page(other_level, other),
            self.page_at(start, level, ordinal) == self.page_at(start, other_level, other),
        ensures
            level == other_level,
            ordinal == other,
    {
        use_type_invariant(self);
        if level < other_level {
            self.lemma_offsets(level, other_level);
        } else if other_level < level {
            self.lemma_offsets(other_level, level);
        }
    }

    pub fn new(len: u64) -> (r: Result<Self, Error>)
        ensures
            r is Ok <==> len <= MAX_IMAGE_BYTES,
            r matches Ok(layout) ==> layout.image_chunks() == (len + 4095) / 4096,
    {
        if len > MAX_IMAGE_BYTES {
            return Err(Error::Bounds);
        }
        let chunks = if len == 0 { 0 } else { (len - 1) / BLOCK_BYTES as u64 + 1 };
        assert(chunks == (len + 4095) / 4096) by {
            if len > 0 {
                vstd::arithmetic::div_mod::lemma_div_plus_one(len - 1, 4096);
                assert(len - 1 + 4096 == len + 4095);
            }
        }
        let mut offsets = [0u64; MAX_LEVELS];
        let mut levels = 0usize;
        let mut blocks = 0u64;
        let mut entries = chunks;
        if chunks == 0 {
            return Ok(Self { len, chunks, offsets, levels, blocks });
        }
        proof {
            assert(most(8) == 1) by (compute);
            assert(most(0) == 0x2_0000_0000_0000) by (compute);
        }
        loop
            invariant
                len <= MAX_IMAGE_BYTES,
                chunks > 0,
                chunks == (len + 4095) / 4096,
                most(8) == 1,
                0 < entries <= most(levels as nat),
                levels > 0 ==> entries > 1,
                levels < 8,
                blocks <= levels * 0x2_0000_0000_0000,
                laid(offsets@, levels as int, blocks, chunks as int),
                entries == (if levels == 0 {
                    chunks as int
                } else {
                    width_in(offsets@, levels as int, blocks, levels - 1)
                }),
            decreases 8 - levels,
        {
            let width = (entries - 1) / FANOUT + 1;
            proof {
                lemma_most((levels + 1) as nat);
                lemma_laid(
                    offsets@, levels as int, blocks, chunks as int, (blocks + width) as u64,
                );
            }
            offsets[levels] = blocks;
            levels += 1;
            blocks += width;
            if width == 1 {
                assert(width_in(offsets@, levels as int, blocks, levels - 1) == 1);
                assert(chunks > 0);
                return Ok(Self { len, chunks, offsets, levels, blocks });
            }
            entries = width;
        }
    }

    pub const fn bytes(self) -> u64 {
        self.len
    }

    pub const fn chunks(self) -> (r: u64)
        ensures
            r == self.image_chunks(),
    {
        self.chunks
    }

    pub const fn blocks(self) -> (r: u64)
        ensures
            r == self.extent(),
    {
        self.blocks
    }

    pub const fn levels(self) -> (r: usize)
        ensures
            r == self.height(),
            r < MAX_LEVELS,
    {
        proof {
            use_type_invariant(&self);
        }
        self.levels
    }

    fn width_of(self, level: usize) -> (r: u64)
        requires
            level < self.height(),
        ensures
            r == self.width(level as int),
            0 < r <= self.extent(),
    {
        proof {
            use_type_invariant(&self);
            self.lemma_offsets(0, level as int);
            self.lemma_offsets(level as int, level + 1);
            self.lemma_offsets(level + 1, self.levels as int);
            self.lemma_width(level as int);
        }
        let end = if level + 1 < self.levels { self.offsets[level + 1] } else { self.blocks };
        end - self.offsets[level]
    }

    // The block of a manifest page, where the image has that page.
    pub fn page(self, start: u64, level: usize, ordinal: u64) -> (r: Option<u64>)
        ensures
            r is Some <==> self.has_page(level as int, ordinal as int)
                && start + self.extent() <= u64::MAX,
            r matches Some(block) ==> {
                &&& block == self.page_at(start as int, level as int, ordinal as int)
                &&& start <= block < start + self.extent()
            },
    {
        if level >= self.levels || ordinal >= self.width_of(level)
            || start.checked_add(self.blocks).is_none() {
            return None;
        }
        proof {
            use_type_invariant(&self);
            self.lemma_offsets(0, level as int);
            self.lemma_offsets(level as int, self.levels as int);
        }
        Some(start + self.offsets[level] + ordinal)
    }

    // How many entries that page holds once the manifest is whole.
    pub fn entries(self, level: usize, ordinal: u64) -> (r: Option<u64>)
        ensures
            r is Some <==> self.has_page(level as int, ordinal as int),
            r matches Some(count) ==> {
                &&& 0 < count <= FANOUT
                &&& ordinal * 102 + count <= self.below(level as int)
                &&& count < 102 ==> ordinal * 102 + count == self.below(level as int)
            },
    {
        if level >= self.levels || ordinal >= self.width_of(level) {
            return None;
        }
        let entries = if level == 0 { self.chunks } else { self.width_of(level - 1) };
        proof {
            use_type_invariant(&self);
            self.lemma_width(level as int);
        }
        Some((entries - ordinal * FANOUT).min(FANOUT))
    }
}

proof fn lemma_most(level: nat)
    requires
        level > 0,
        level <= 8,
    ensures
        most(level) == pages(most((level - 1) as nat)),
        1 <= most(level) <= 0x2_0000_0000_0000,
    decreases level,
{
    if level > 1 {
        lemma_most((level - 1) as nat);
    }
}

fn slot_at(slot: u64) -> (r: usize)
    requires
        slot < FANOUT,
    ensures
        r == 16 + 40 * slot,
        r + 40 <= BLOCK_BYTES,
{
    HEADER + slot as usize * ENTRY_BYTES
}

// What entry `slot` of a manifest page names.
pub fn reference(page: &Block, slot: u64) -> (r: Option<Reference>)
    ensures
        r is Some <==> slot < FANOUT,
        r matches Some(reference) ==> reference.view() == name_at(page@, 16 + 40 * slot),
{
    if slot >= FANOUT {
        return None;
    }
    Some(Reference::decode(page, slot_at(slot)))
}

pub fn is_page(page: &Block, level: usize, count: u64) -> (r: bool)
    ensures
        r ==> page@.take(8) == MAGIC@ && page@[9] == count,
{
    has_magic(page, MAGIC) && usize::from(page[8]) == level && u64::from(page[9]) == count
}

spec fn first_settled(page: Seq<u8>, count: int, known: Set<Name>) -> bool {
    forall|slot: int| 0 <= slot < count
        ==> (#[trigger] name_at(page, 16 + 40 * slot)).settled(known)
}

proof fn lemma_name_kept(before: Seq<u8>, after: Seq<u8>, at: int, end: int)
    requires
        before.len() == after.len(),
        0 <= at,
        at + 40 <= end <= before.len(),
        before.take(end) == after.take(end),
    ensures
        name_at(before, at) == name_at(after, at),
{
    assert(before.subrange(at, at + 8) =~= before.take(end).subrange(at, at + 8));
    assert(after.subrange(at, at + 8) =~= after.take(end).subrange(at, at + 8));
    assert(before.subrange(at + 8, at + 40) =~= before.take(end).subrange(at + 8, at + 40));
    assert(after.subrange(at + 8, at + 40) =~= after.take(end).subrange(at + 8, at + 40));
}

fn put_entry(page: &mut Block, slot: u64, reference: Reference)
    requires
        slot < FANOUT,
    ensures
        forall|known| #[trigger] first_settled(old(page)@, slot as int, known)
            && reference.view().settled(known) ==> first_settled(final(page)@, slot + 1, known),
{
    let ghost before = page@;
    reference.encode(page, slot_at(slot));
    proof {
        assert forall|i: int| 0 <= i < slot implies #[trigger] name_at(page@, 16 + 40 * i)
            == name_at(before, 16 + 40 * i) by {
            lemma_name_kept(before, page@, 16 + 40 * i, 16 + 40 * slot);
        }
    };
}

fn seal<B: Blocks>(blocks: &mut B, block: u64, level: usize, count: u64, page: &mut Block) -> (r:
    Result<Reference, Error>)
    requires
        level < MAX_LEVELS,
        0 < count <= FANOUT,
        first_settled(old(page)@, count as int, old(blocks).known()),
    ensures
        old(blocks).known().subset_of(final(blocks).known()),
        r matches Ok(reference) ==> {
            &&& reference.block == block
            &&& final(blocks).known().contains(reference.view())
        },
{
    let ghost before = page@;
    let end = HEADER + count as usize * ENTRY_BYTES;
    head(page, MAGIC, level as u8, count as u8, end);
    proof {
        assert forall|slot: int| 0 <= slot < page@[9] implies (#[trigger] named(page@, slot))
            .settled(blocks.known()) by {
            let at = 16 + 40 * slot;
            let (old, new) = (before.subrange(16, end as int), page@.subrange(16, end as int));
            assert(old.subrange(at - 16, at - 8) =~= before.subrange(at, at + 8));
            assert(new.subrange(at - 16, at - 8) =~= page@.subrange(at, at + 8));
            assert(old.subrange(at - 8, at + 24) =~= before.subrange(at + 8, at + 40));
            assert(new.subrange(at - 8, at + 24) =~= page@.subrange(at + 8, at + 40));
            assert(name_at(before, at).settled(blocks.known()));
        }
    }
    write_page(blocks, block, page)
}

impl Builder {
    // Every reference the builder holds is empty or was named or written before.
    pub closed spec fn wf(self, known: Set<Name>) -> bool {
        &&& self.next <= self.layout.chunks
        &&& self.start + self.layout.blocks <= u64::MAX
        &&& self.next < self.layout.chunks ==> first_settled(
            self.leaf@, (self.next % 102) as int, known,
        )
        &&& forall|level: int| 0 <= level < MAX_LEVELS
            ==> (#[trigger] self.frontier@[level]).view().settled(known)
        &&& self.next == self.layout.chunks ==> self.root is Some
        &&& self.root matches Some(root) ==> {
            &&& root.view().settled(known)
            &&& self.layout.chunks > 0 ==> root.block == self.start + self.layout.blocks - 1
        }
    }

    pub closed spec fn recorded(self) -> int {
        self.next as int
    }

    pub closed spec fn plan(self) -> Layout {
        self.layout
    }

    pub closed spec fn first(self) -> u64 {
        self.start
    }

    pub proof fn lemma_known_grows(self, known: Set<Name>, more: Set<Name>)
        requires
            self.wf(known),
            known.subset_of(more),
        ensures
            self.wf(more),
    {
        if self.next < self.layout.chunks {
            assert forall|slot: int| 0 <= slot < self.next % 102 implies (#[trigger] name_at(
                self.leaf@, 16 + 40 * slot,
            )).settled(more) by {}
        }
    }

    pub fn new(layout: Layout, start: u64) -> (r: Option<Self>)
        ensures
            r is Some <==> start + layout.extent() <= u64::MAX,
            r matches Some(builder) ==> {
                &&& forall|known| builder.wf(known)
                &&& builder.recorded() == 0
                &&& builder.plan() == layout
                &&& builder.first() == start
            },
    {
        start.checked_add(layout.blocks)?;
        let root = if layout.chunks == 0 { Some(Reference::EMPTY) } else { None };
        Some(Self {
            layout,
            start,
            next: 0,
            leaf: [0; BLOCK_BYTES],
            frontier: [Reference::EMPTY; MAX_LEVELS],
            root,
        })
    }

    // Takes the image's next chunk and writes every page it completes, each before its parent.
    pub fn record<B: Blocks>(
        &mut self,
        blocks: &mut B,
        reference: Reference,
        work: &mut Block,
    ) -> (r: Result<(), Error>)
        requires
            old(self).wf(old(blocks).known()),
            reference.view().settled(old(blocks).known()),
        ensures
            old(blocks).known().subset_of(final(blocks).known()),
            final(self).plan() == old(self).plan(),
            final(self).first() == old(self).first(),
            r is Ok ==> {
                &&& final(self).wf(final(blocks).known())
                &&& final(self).recorded() == old(self).recorded() + 1
            },
    {
        let layout = self.layout;
        proof {
            use_type_invariant(&layout);
        }
        if self.next >= layout.chunks {
            return Err(Error::Bounds);
        }
        let slot = self.next % FANOUT;
        let mut ordinal = self.next / FANOUT;
        proof {
            layout.lemma_width(0);
        }
        put_entry(&mut self.leaf, slot, reference);
        self.next += 1;
        let ghost last = self.next == layout.chunks;
        let count = layout.entries(0, ordinal).ok_or(Error::Bounds)?;
        if slot + 1 != count {
            return Ok(());
        }
        let block = layout.page(self.start, 0, ordinal).ok_or(Error::Bounds)?;
        let mut child = seal(blocks, block, 0, count, &mut self.leaf)?;
        let mut level = 1usize;
        while level < layout.levels
            invariant
                layout.wf(),
                layout == self.layout,
                self.layout == old(self).layout,
                self.start == old(self).start,
                self.next == old(self).next + 1,
                self.next <= layout.chunks,
                self.next % 102 == 0 || self.next == layout.chunks,
                last == (self.next == layout.chunks),
                self.start + layout.blocks <= u64::MAX,
                self.root matches Some(root) ==> {
                    &&& root.view().settled(blocks.known())
                    &&& root.block == self.start + self.layout.blocks - 1
                },
                1 <= level <= layout.levels,
                old(blocks).known().subset_of(blocks.known()),
                child.view().settled(blocks.known()),
                child.block == layout.page_at(self.start as int, level - 1, ordinal as int),
                0 <= ordinal < layout.width(level - 1),
                last ==> ordinal == layout.width(level - 1) - 1,
                forall|i: int| 0 <= i < MAX_LEVELS
                    ==> (#[trigger] self.frontier@[i]).view().settled(blocks.known()),
            decreases layout.levels - level,
        {
            let slot = ordinal % FANOUT;
            ordinal /= FANOUT;
            proof {
                layout.lemma_width(level as int);
            }
            if slot != 0 {
                blocks.load(self.frontier[level], work)?;
                if !is_page(work, level, slot) {
                    return Err(Error::Corrupt);
                }
                assert forall|i: int| 0 <= i < slot implies (#[trigger] name_at(
                    work@, 16 + 40 * i,
                )).settled(blocks.known()) by {
                    assert(named(work@, i).settled(blocks.known()));
                };
            }
            assert(first_settled(work@, slot as int, blocks.known()));
            put_entry(work, slot, child);
            let block = layout.page(self.start, level, ordinal).ok_or(Error::Bounds)?;
            child = seal(blocks, block, level, slot + 1, work)?;
            let count = layout.entries(level, ordinal).ok_or(Error::Bounds)?;
            if slot + 1 != count {
                assert(!last);
                let ghost before = self.frontier@;
                self.frontier[level] = child;
                assert(self.frontier@ =~= before.update(level as int, child));
                return Ok(());
            }
            level += 1;
        }
        proof {
            assert(layout.width(layout.levels - 1) == 1);
        }
        self.root = Some(child);
        Ok(())
    }

    // The root of the whole manifest, once every chunk has been recorded.
    pub fn root(&self) -> (r: Option<Reference>)
        ensures
            r is Some ==> self.recorded() == self.plan().image_chunks(),
            forall|known| #[trigger] self.wf(known) ==> {
                &&& self.recorded() == self.plan().image_chunks() ==> r is Some
                &&& r matches Some(root) ==> root.view().settled(known) && (
                    self.recorded() > 0 ==> root.block == self.first() + self.plan().extent() - 1)
            },
    {
        if self.next != self.layout.chunks {
            return None;
        }
        self.root
    }
}

} // verus!
