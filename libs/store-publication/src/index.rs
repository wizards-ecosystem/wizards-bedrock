#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_verify};

use crate::Allocation;
#[cfg(verus_only)]
use crate::BLOCK_BYTES;
use crate::block::{
    Block, Blocks, Digest, Error, HEADER, Reference, has_magic, head, number, put, put_number,
    write_page, zero_from,
};
#[cfg(verus_only)]
use crate::block::{Name, name_at, named, names_settled, number_at};

#[verus_verify]
const KEY_BYTES: usize = 33;
#[verus_verify]
const ENTRY_BYTES: usize = 81;
// A node has a spare entry while a split is in preparation.
#[verus_verify]
const MAX_ENTRIES: usize = 49;
#[verus_verify]
const MAX_HEIGHT: usize = 16;

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub struct Key([u8; KEY_BYTES]);

#[verus_verify]
#[derive(Clone, Copy, Debug)]
pub struct Value {
    pub reference: Reference,
    pub len: u64,
}

#[verus_verify]
#[derive(Clone, Copy, Debug)]
struct Entry {
    key: Key,
    value: Value,
}

#[verus_verify]
#[derive(Clone, Copy, Debug)]
struct Node {
    level: u8,
    count: usize,
}

#[verus_verify]
#[derive(Clone, Copy, Debug)]
struct Step {
    reference: Reference,
    slot: usize,
}

verus! {

pub const MAGIC: [u8; 8] = *b"WZIDX001";

spec fn first_smaller(a: Seq<u8>, b: Seq<u8>, at: int) -> bool {
    a[at] < b[at] && forall|i: int| 0 <= i < at ==> a[i] == b[i]
}

spec fn less(a: Seq<u8>, b: Seq<u8>) -> bool {
    exists|at: int| 0 <= at < 33 && first_smaller(a, b, at)
}

proof fn lemma_less(a: Seq<u8>, b: Seq<u8>, c: Seq<u8>)
    ensures
        !less(a, a),
        less(a, b) ==> !less(b, a),
        less(a, b) && less(b, c) ==> less(a, c),
{
    if less(a, b) {
        let i = choose|at: int| 0 <= at < 33 && first_smaller(a, b, at);
        if less(b, a) {
            let j = choose|at: int| 0 <= at < 33 && first_smaller(b, a, at);
            assert(i < j || j < i || i == j);
        }
        if less(b, c) {
            let j = choose|at: int| 0 <= at < 33 && first_smaller(b, c, at);
            let at = if i < j { i } else { j };
            assert(first_smaller(a, c, at));
        }
    }
}

spec fn slot_of(page: Seq<u8>, slot: int) -> Seq<u8> {
    page.subrange(16 + 81 * slot, 16 + 81 * slot + 81)
}

spec fn slots(page: Seq<u8>, count: int) -> Seq<Seq<u8>> {
    Seq::new(count as nat, |slot: int| slot_of(page, slot))
}

spec fn key_of(slot: Seq<u8>) -> Seq<u8> {
    slot.take(33)
}

spec fn sorted(slots: Seq<Seq<u8>>) -> bool {
    forall|i: int, j: int| 0 <= i < j < slots.len()
        ==> less(key_of(#[trigger] slots[i]), key_of(#[trigger] slots[j]))
}

spec fn all_settled(slots: Seq<Seq<u8>>, known: Set<Name>) -> bool {
    forall|i: int| 0 <= i < slots.len() ==> name_at(#[trigger] slots[i], 33).settled(known)
}

// The key belongs before what is now at `slot` and after what precedes it.
spec fn belongs(slots: Seq<Seq<u8>>, slot: int, key: Seq<u8>) -> bool {
    &&& slot > 0 ==> less(key_of(slots[slot - 1]), key)
    &&& slot < slots.len() ==> less(key, key_of(slots[slot]))
}

proof fn lemma_insert_keeps_order(before: Seq<Seq<u8>>, slot: int, entry: Seq<u8>)
    requires
        sorted(before),
        0 <= slot <= before.len(),
        belongs(before, slot, key_of(entry)),
    ensures
        sorted(before.insert(slot, entry)),
{
    let after = before.insert(slot, entry);
    assert forall|i: int, j: int| 0 <= i < j < after.len() implies less(
        key_of(#[trigger] after[i]), key_of(#[trigger] after[j]),
    ) by {
        if i == slot && j > slot + 1 {
            lemma_less(key_of(entry), key_of(before[slot]), key_of(before[j - 1]));
        } else if j == slot && i < slot - 1 {
            lemma_less(key_of(before[i]), key_of(before[slot - 1]), key_of(entry));
        }
    }
}

proof fn lemma_named(page: Seq<u8>, slot: int)
    requires
        page.len() == BLOCK_BYTES,
        0 <= slot < 50,
        page.take(8) == MAGIC@,
    ensures
        named(page, slot) == name_at(slot_of(page, slot), 33),
{
    assert(MAGIC@ != crate::manifest::MAGIC@) by {
        reveal_byteslit(b"WZIDX001");
        reveal_byteslit(b"WZMNF001");
        assert(MAGIC@[2] != crate::manifest::MAGIC@[2]);
    }
    let at = 16 + 81 * slot;
    assert(slot_of(page, slot).subrange(33, 41) =~= page.subrange(at + 33, at + 41));
    assert(slot_of(page, slot).subrange(41, 73) =~= page.subrange(at + 41, at + 73));
}

impl Key {
    pub closed spec fn view(self) -> Seq<u8> {
        self.0@
    }

    pub fn image(hash: Digest) -> (r: Self)
        ensures
            r.view() == seq![0u8] + hash@,
    {
        Self::new(0, hash)
    }

    pub(crate) fn chunk(hash: Digest) -> (r: Self)
        ensures
            r.view() == seq![1u8] + hash@,
    {
        Self::new(1, hash)
    }

    fn new(kind: u8, hash: Digest) -> (r: Self)
        ensures
            r.view() == seq![kind] + hash@,
    {
        let mut key = [kind; KEY_BYTES];
        key[1..].copy_from_slice(&hash);
        assert(key@ =~= seq![kind] + hash@);
        Self(key)
    }

    fn less(&self, other: &Self) -> (r: bool)
        ensures
            r == less(self.view(), other.view()),
    {
        let mut i = 0;
        while i < KEY_BYTES
            invariant
                i <= KEY_BYTES,
                forall|j: int| 0 <= j < i ==> self.0@[j] == other.0@[j],
            decreases KEY_BYTES - i,
        {
            if self.0[i] != other.0[i] {
                proof {
                    if self.0@[i as int] < other.0@[i as int] {
                        assert(first_smaller(self.view(), other.view(), i as int));
                    } else if less(self.view(), other.view()) {
                        let at = choose|at: int| 0 <= at < 33
                            && first_smaller(self.view(), other.view(), at);
                        assert(at < i || at == i || at > i);
                    }
                }
                return self.0[i] < other.0[i];
            }
            i += 1;
        }
        false
    }
}

impl Entry {
    spec fn is(self, slot: Seq<u8>) -> bool {
        &&& key_of(slot) == self.key.view()
        &&& name_at(slot, 33) == self.value.reference.view()
        &&& number_at(slot, 73) == self.value.len
    }
}

impl Node {
    spec fn slots(self, page: Seq<u8>) -> Seq<Seq<u8>> {
        slots(page, self.count as int)
    }

    fn offset(slot: usize) -> (r: usize)
        requires
            slot <= MAX_ENTRIES + 1,
        ensures
            r == 16 + 81 * slot,
            r <= 4066,
    {
        HEADER + slot * ENTRY_BYTES
    }

    fn key(page: &Block, slot: usize) -> (r: Key)
        requires
            slot <= MAX_ENTRIES,
        ensures
            r.view() == key_of(slot_of(page@, slot as int)),
    {
        let start = Self::offset(slot);
        let mut key = [0; KEY_BYTES];
        key.copy_from_slice(&page[start..start + KEY_BYTES]);
        assert(key@ =~= key_of(slot_of(page@, slot as int)));
        Key(key)
    }

    fn entry(page: &Block, slot: usize) -> (r: Entry)
        requires
            slot <= MAX_ENTRIES,
        ensures
            r.is(slot_of(page@, slot as int)),
    {
        let start = Self::offset(slot);
        proof {
            let bytes = slot_of(page@, slot as int);
            assert(bytes.subrange(33, 41) =~= page@.subrange(start + 33, start + 41));
            assert(bytes.subrange(41, 73) =~= page@.subrange(start + 41, start + 73));
            assert(bytes.subrange(73, 81) =~= page@.subrange(start + 73, start + 81));
        }
        Entry {
            key: Self::key(page, slot),
            value: Value {
                reference: Reference::decode(page, start + KEY_BYTES),
                len: number(page, start + KEY_BYTES + 40),
            },
        }
    }

    fn put(page: &mut Block, slot: usize, entry: Entry)
        requires
            slot <= MAX_ENTRIES,
        ensures
            entry.is(slot_of(final(page)@, slot as int)),
            forall|i: int| 0 <= i < 50 && i != slot
                ==> #[trigger] slot_of(final(page)@, i) == slot_of(old(page)@, i),
    {
        let start = Self::offset(slot);
        let ghost before = page@;
        put(page, start, &entry.key.0);
        let ghost keyed = page@;
        entry.value.reference.encode(page, start + KEY_BYTES);
        let ghost linked = page@;
        put_number(page, start + KEY_BYTES + 40, entry.value.len);
        proof {
            let (at, bytes) = (start as int, slot_of(page@, slot as int));
            assert(forall|i: int| #![auto] 0 <= i < at + 73 ==> page@[i] == linked[i]);
            assert(forall|i: int| #![auto] 0 <= i < at + 33 ==> linked.take(at + 33)[i] == linked[i]);
            assert(forall|i: int| #![auto] 0 <= i < at + 33 ==> keyed.take(at + 33)[i] == keyed[i]);
            assert(forall|i: int| #![auto] at + 73 <= i < 4096
                ==> linked[i] == linked.skip(at + 73)[i - at - 73]);
            assert(forall|i: int| #![auto] at + 73 <= i < 4096
                ==> keyed[i] == keyed.skip(at + 73)[i - at - 73]);
            assert(key_of(bytes) =~= entry.key.0@);
            assert(bytes.subrange(33, 41) =~= linked.subrange(at + 33, at + 41));
            assert(bytes.subrange(41, 73) =~= linked.subrange(at + 41, at + 73));
            assert(bytes.subrange(73, 81) =~= page@.subrange(at + 73, at + 81));
            assert forall|i: int| 0 <= i < 50 && i != slot implies #[trigger] slot_of(page@, i)
                == slot_of(before, i) by {
                assert(slot_of(page@, i) =~= slot_of(before, i));
            }
        };
    }

    fn fits(self, page: &Block, slot: usize, key: &Key, next: usize) -> (r: bool)
        requires
            self.count <= MAX_ENTRIES + 1,
            slot <= next <= self.count,
        ensures
            r == ((slot > 0 ==> less(key_of(slot_of(page@, slot - 1)), key.view())) && (next
                < self.count ==> less(key.view(), key_of(slot_of(page@, next as int))))),
    {
        (slot == 0 || Self::key(page, slot - 1).less(key)) && (next == self.count || key.less(
            &Self::key(page, next),
        ))
    }

    // Refuses an entry that would break the order of the keys.
    fn insert(&mut self, page: &mut Block, slot: usize, entry: Entry) -> (r: bool)
        requires
            old(self).count <= MAX_ENTRIES,
            slot <= old(self).count,
            sorted(old(self).slots(old(page)@)),
        ensures
            r == belongs(old(self).slots(old(page)@), slot as int, entry.key.view()),
            r ==> {
                let added = slot_of(final(page)@, slot as int);
                &&& final(self).level == old(self).level
                &&& final(self).count == old(self).count + 1
                &&& entry.is(added)
                &&& final(self).slots(final(page)@) == old(self).slots(old(page)@).insert(
                    slot as int, added,
                )
                &&& sorted(final(self).slots(final(page)@))
            },
    {
        if !self.fits(page, slot, &entry.key, slot) {
            return false;
        }
        let ghost before = page@;
        let (start, end) = (Self::offset(slot), Self::offset(self.count));
        page.copy_within(start..end, start + ENTRY_BYTES);
        let ghost moved = page@;
        proof {
            assert forall|i: int| 0 <= i < slot implies #[trigger] slot_of(moved, i) == slot_of(
                before, i,
            ) by {
                assert(slot_of(moved, i) =~= slot_of(before, i));
            }
            assert forall|i: int| slot < i <= self.count implies #[trigger] slot_of(moved, i)
                == slot_of(before, i - 1) by {
                assert(slot_of(moved, i) =~= slot_of(before, i - 1));
            }
        }
        Self::put(page, slot, entry);
        self.count += 1;
        proof {
            let added = slot_of(page@, slot as int);
            assert(self.slots(page@) =~= old(self).slots(before).insert(slot as int, added));
            lemma_insert_keeps_order(old(self).slots(before), slot as int, added);
        }
        true
    }

    fn replace(self, page: &mut Block, slot: usize, entry: Entry) -> (r: bool)
        requires
            slot < self.count <= MAX_ENTRIES,
            sorted(self.slots(old(page)@)),
        ensures
            r ==> {
                let added = slot_of(final(page)@, slot as int);
                &&& entry.is(added)
                &&& self.slots(final(page)@) == self.slots(old(page)@).update(slot as int, added)
                &&& sorted(self.slots(final(page)@))
            },
    {
        if !self.fits(page, slot, &entry.key, slot + 1) {
            return false;
        }
        let ghost before = self.slots(page@);
        Self::put(page, slot, entry);
        proof {
            let added = slot_of(page@, slot as int);
            let without = before.remove(slot as int);
            assert(self.slots(page@) =~= before.update(slot as int, added));
            assert(self.slots(page@) =~= without.insert(slot as int, added));
            assert forall|i: int, j: int| 0 <= i < j < without.len() implies less(
                key_of(#[trigger] without[i]), key_of(#[trigger] without[j]),
            ) by {
                let (a, b) = (if i < slot { i } else { i + 1 }, if j < slot { j } else { j + 1 });
                assert(without[i] == before[a] && without[j] == before[b]);
            }
            lemma_insert_keeps_order(without, slot as int, added);
        }
        true
    }

    fn lower_bound(self, page: &Block, target: &Key) -> (r: usize)
        requires
            self.count <= MAX_ENTRIES + 1,
            sorted(self.slots(page@)),
        ensures
            r <= self.count,
            forall|i: int| 0 <= i < r
                ==> less(key_of(#[trigger] self.slots(page@)[i]), target.view()),
            forall|i: int| r <= i < self.count
                ==> !less(key_of(#[trigger] self.slots(page@)[i]), target.view()),
    {
        let ghost held = self.slots(page@);
        let (mut start, mut end) = (0, self.count);
        while start < end
            invariant
                start <= end <= self.count <= MAX_ENTRIES + 1,
                held == self.slots(page@),
                sorted(held),
                forall|i: int| 0 <= i < start ==> less(key_of(#[trigger] held[i]), target.view()),
                forall|i: int| end <= i < self.count
                    ==> !less(key_of(#[trigger] held[i]), target.view()),
            decreases end - start,
        {
            let middle = start + (end - start) / 2;
            let smaller = Self::key(page, middle).less(target);
            proof {
                let key = key_of(held[middle as int]);
                assert(held[middle as int] == slot_of(page@, middle as int));
                assert forall|i: int| 0 <= i < self.count implies {
                    &&& i < middle && smaller ==> less(key_of(#[trigger] held[i]), target.view())
                    &&& i > middle && !smaller ==> !less(key_of(held[i]), target.view())
                } by {
                    if i < middle {
                        lemma_less(key_of(held[i]), key, target.view());
                    } else if i > middle {
                        lemma_less(key, key_of(held[i]), target.view());
                    }
                }
            }
            if smaller {
                start = middle + 1;
            } else {
                end = middle;
            }
        }
        start
    }

    // The entry a leaf holds under a key, if it holds one.
    fn find(self, page: &Block, target: &Key) -> (r: Option<Entry>)
        requires
            self.count <= MAX_ENTRIES + 1,
            sorted(self.slots(page@)),
        ensures
            r matches Some(entry) ==> entry.key.view() == target.view() && exists|i: int|
                0 <= i < self.count && entry.is(#[trigger] self.slots(page@)[i]),
            forall|i: int| 0 <= i < self.count && key_of(#[trigger] self.slots(page@)[i])
                == target.view() ==> r is Some && r->Some_0.is(self.slots(page@)[i]),
    {
        let slot = self.lower_bound(page, target);
        let ghost held = self.slots(page@);
        proof {
            assert forall|i: int| 0 <= i < self.count && key_of(#[trigger] held[i])
                == target.view() implies i == slot && !less(target.view(), key_of(held[i])) by {
                lemma_less(target.view(), target.view(), target.view());
                if slot < i {
                    assert(less(key_of(held[slot as int]), key_of(held[i])));
                }
            }
        }
        if slot == self.count {
            return None;
        }
        let entry = Self::entry(page, slot);
        assert(entry.is(held[slot as int]));
        if target.less(&entry.key) {
            return None;
        }
        proof {
            lemma_unordered(entry.key.view(), target.view());
        }
        Some(entry)
    }

    fn load<B: Blocks>(
        blocks: &mut B,
        tail: u64,
        reference: Reference,
        parent: Option<(u8, Key)>,
        page: &mut Block,
    ) -> (r: Result<Self, Error>)
        ensures
            old(blocks).known().subset_of(final(blocks).known()),
            r matches Ok(node) ==> {
                &&& final(blocks).known().contains(reference.view())
                &&& 1 <= node.count <= MAX_ENTRIES
                &&& node.level < MAX_HEIGHT
                &&& parent matches Some((level, _)) ==> node.level + 1 == level
                &&& sorted(node.slots(final(page)@))
                &&& all_settled(node.slots(final(page)@), final(blocks).known())
            },
    {
        if !reference.present(tail) {
            return Err(Error::Corrupt);
        }
        blocks.load(reference, page)?;
        let level = page[8];
        let count = usize::from(page[9]);
        if !has_magic(page, MAGIC) || usize::from(level) >= MAX_HEIGHT || count == 0
            || count > MAX_ENTRIES {
            return Err(Error::Corrupt);
        }
        let mut reserved = 10;
        while reserved < HEADER
            invariant
                10 <= reserved <= HEADER,
                old(blocks).known().subset_of(blocks.known()),
            decreases HEADER - reserved,
        {
            if page[reserved] != 0 {
                return Err(Error::Corrupt);
            }
            reserved += 1;
        }
        if !zero_from(page, Self::offset(count)) {
            return Err(Error::Corrupt);
        }
        let mut slot = 1;
        let mut last = Self::key(page, 0);
        if last.0[0] > 1 || level != 0 && !Self::names_child(page, 0, tail) {
            return Err(Error::Corrupt);
        }
        while slot < count
            invariant
                1 <= slot <= count <= MAX_ENTRIES,
                old(blocks).known().subset_of(blocks.known()),
                last.view() == key_of(slot_of(page@, slot - 1)),
                sorted(slots(page@, slot as int)),
            decreases count - slot,
        {
            let key = Self::key(page, slot);
            if key.0[0] > 1 || !last.less(&key) || level != 0 && !Self::names_child(
                page,
                slot,
                tail,
            ) {
                return Err(Error::Corrupt);
            }
            proof {
                let held = slots(page@, slot as int);
                let added = slot_of(page@, slot as int);
                assert(slots(page@, slot + 1) =~= held.insert(slot as int, added));
                lemma_insert_keeps_order(held, slot as int, added);
            }
            last = key;
            slot += 1;
        }
        let expected = match parent {
            Some((above, ceiling)) => above > 0 && level == above - 1 && !last.less(&ceiling)
                && !ceiling.less(&last),
            None => true,
        };
        if !expected {
            return Err(Error::Corrupt);
        }
        proof {
            assert forall|i: int| 0 <= i < count implies name_at(
                #[trigger] slots(page@, count as int)[i], 33,
            ).settled(blocks.known()) by {
                lemma_named(page@, i);
                assert(named(page@, i).settled(blocks.known()));
            }
        }
        Ok(Self { level, count })
    }

    fn names_child(page: &Block, slot: usize, tail: u64) -> bool
        requires
            slot <= MAX_ENTRIES,
    {
        let value = Self::entry(page, slot).value;
        value.len == 0 && value.reference.present(tail)
    }

    fn write<B: Blocks>(self, blocks: &mut B, block: u64, page: &mut Block) -> (r: Result<
        Entry,
        Error,
    >)
        requires
            1 <= self.count <= MAX_ENTRIES,
            sorted(self.slots(old(page)@)),
            all_settled(self.slots(old(page)@), old(blocks).known()),
        ensures
            old(blocks).known().subset_of(final(blocks).known()),
            r matches Ok(entry) ==> {
                &&& entry.key.view() == key_of(self.slots(old(page)@).last())
                &&& final(blocks).known().contains(entry.value.reference.view())
            },
    {
        let ghost before = page@;
        let end = Self::offset(self.count);
        head(page, MAGIC, self.level, self.count as u8, end);
        proof {
            let (old, new) = (before.subrange(16, end as int), page@.subrange(16, end as int));
            assert forall|i: int| 0 <= i < self.count implies #[trigger] slot_of(page@, i)
                == slot_of(before, i) by {
                assert(slot_of(page@, i) =~= new.subrange(81 * i, 81 * i + 81));
                assert(slot_of(before, i) =~= old.subrange(81 * i, 81 * i + 81));
            }
            assert forall|i: int| 0 <= i < page@[9] implies (#[trigger] named(page@, i)).settled(
                blocks.known(),
            ) by {
                lemma_named(page@, i);
                assert(name_at(self.slots(before)[i], 33).settled(blocks.known()));
            }
        }
        let reference = write_page(blocks, block, page)?;
        Ok(Entry { key: Self::key(page, self.count - 1), value: Value { reference, len: 0 } })
    }

    fn write_changed<B: Blocks>(
        self,
        blocks: &mut B,
        block: u64,
        allocation: &mut Allocation,
        page: &mut Block,
        extra: &mut Block,
    ) -> (r: Result<(Entry, Option<Entry>), Error>)
        requires
            1 <= self.count <= MAX_ENTRIES + 1,
            sorted(self.slots(old(page)@)),
            all_settled(self.slots(old(page)@), old(blocks).known()),
        ensures
            old(blocks).known().subset_of(final(blocks).known()),
            r matches Ok((left, right)) ==> {
                let known = final(blocks).known();
                &&& known.contains(left.value.reference.view())
                &&& right matches Some(right) ==> known.contains(right.value.reference.view())
            },
    {
        let block = allocation.replace(block).ok_or(Error::Capacity)?;
        if self.count <= MAX_ENTRIES {
            return Ok((self.write(blocks, block, page)?, None));
        }
        let split = self.count / 2;
        let right_block = allocation.take(1).ok_or(Error::Capacity)?;
        let (from, end) = (Self::offset(split), Self::offset(self.count));
        put(extra, HEADER, &page[from..end]);
        let right = Self { level: self.level, count: self.count - split };
        let left = Self { level: self.level, count: split };
        proof {
            let held = self.slots(page@);
            assert forall|i: int| 0 <= i < right.count implies #[trigger] slot_of(extra@, i)
                == held[split + i] by {
                assert(slot_of(extra@, i) =~= slot_of(page@, split + i));
            }
            assert forall|i: int, j: int| 0 <= i < j < right.count implies less(
                key_of(#[trigger] right.slots(extra@)[i]),
                key_of(#[trigger] right.slots(extra@)[j]),
            ) by {
                assert(right.slots(extra@)[i] == held[split + i]);
                assert(right.slots(extra@)[j] == held[split + j]);
            }
            assert forall|i: int| 0 <= i < right.count implies name_at(
                #[trigger] right.slots(extra@)[i], 33,
            ).settled(blocks.known()) by {
                assert(right.slots(extra@)[i] == held[split + i]);
            }
            assert(left.slots(page@) =~= held.take(split as int));
        }
        let ghost known = blocks.known();
        let right = right.write(blocks, right_block, extra)?;
        proof {
            lemma_settled_grows(left.slots(page@), known, blocks.known());
        }
        let left = left.write(blocks, block, page)?;
        Ok((left, Some(right)))
    }
}

proof fn lemma_unordered(a: Seq<u8>, b: Seq<u8>)
    requires
        a.len() == 33,
        b.len() == 33,
        !less(a, b),
        !less(b, a),
    ensures
        a == b,
{
    lemma_same_prefix(a, b, 33);
    assert(a =~= b);
}

proof fn lemma_same_prefix(a: Seq<u8>, b: Seq<u8>, end: int)
    requires
        0 <= end <= 33,
        !less(a, b),
        !less(b, a),
    ensures
        forall|i: int| 0 <= i < end ==> a[i] == b[i],
    decreases end,
{
    if end > 0 {
        lemma_same_prefix(a, b, end - 1);
        assert(!first_smaller(a, b, end - 1));
        assert(!first_smaller(b, a, end - 1));
    }
}

proof fn lemma_settled_grows(slots: Seq<Seq<u8>>, known: Set<Name>, more: Set<Name>)
    requires
        all_settled(slots, known),
        known.subset_of(more),
    ensures
        all_settled(slots, more),
{
}

pub fn verify_root<B: Blocks>(
    blocks: &mut B,
    reference: Reference,
    tail: u64,
    page: &mut Block,
) -> (r: Result<(), Error>)
    ensures
        old(blocks).known().subset_of(final(blocks).known()),
{
    if !reference.is_empty() {
        Node::load(blocks, tail, reference, None, page)?;
    }
    Ok(())
}

pub fn find<B: Blocks>(
    blocks: &mut B,
    root: Reference,
    tail: u64,
    target: Key,
    page: &mut Block,
) -> (r: Result<Option<Value>, Error>)
    ensures
        old(blocks).known().subset_of(final(blocks).known()),
        r matches Ok(Some(value)) ==> value.reference.view().settled(final(blocks).known()),
{
    if root.is_empty() {
        return Ok(None);
    }
    let mut node = Node::load(blocks, tail, root, None, page)?;
    while node.level > 0
        invariant
            old(blocks).known().subset_of(blocks.known()),
            1 <= node.count <= MAX_ENTRIES,
            sorted(node.slots(page@)),
            all_settled(node.slots(page@), blocks.known()),
        decreases node.level,
    {
        let slot = node.lower_bound(page, &target);
        if slot == node.count {
            return Ok(None);
        }
        let child = Node::entry(page, slot);
        let parent = Some((node.level, child.key));
        node = Node::load(blocks, tail, child.value.reference, parent, page)?;
    }
    match node.find(page, &target) {
        Some(entry) => Ok(Some(entry.value)),
        None => Ok(None),
    }
}

// Writes the changed path from the leaf up and returns the new root.
pub(crate) fn insert<B: Blocks>(
    blocks: &mut B,
    root: Reference,
    allocation: &mut Allocation,
    (key, value): (Key, Value),
    page: &mut Block,
    extra: &mut Block,
) -> (r: Result<Reference, Error>)
    requires
        value.reference.view().settled(old(blocks).known()),
    ensures
        old(blocks).known().subset_of(final(blocks).known()),
        r matches Ok(root) ==> final(blocks).known().contains(root.view()),
{
    let entry = Entry { key, value };
    if root.is_empty() {
        let block = allocation.take(1).ok_or(Error::Capacity)?;
        let mut leaf = Node { level: 0, count: 0 };
        if !leaf.insert(page, 0, entry) {
            return Err(Error::Corrupt);
        }
        return Ok(leaf.write(blocks, block, page)?.value.reference);
    }
    let mut path = [Step { reference: root, slot: 0 }; MAX_HEIGHT];
    let mut depth = 0usize;
    let mut reference = root;
    let mut node = Node::load(blocks, allocation.tail(), reference, None, page)?;
    while node.level > 0
        invariant
            old(blocks).known().subset_of(blocks.known()),
            value.reference.view().settled(blocks.known()),
            1 <= node.count <= MAX_ENTRIES,
            depth + node.level < MAX_HEIGHT,
            sorted(node.slots(page@)),
            all_settled(node.slots(page@), blocks.known()),
        decreases node.level,
    {
        let slot = node.lower_bound(page, &key).min(node.count - 1);
        path[depth] = Step { reference, slot };
        depth += 1;
        let child = Node::entry(page, slot);
        reference = child.value.reference;
        let parent = Some((node.level, child.key));
        node = Node::load(blocks, allocation.tail(), reference, parent, page)?;
    }
    let slot = node.lower_bound(page, &key);
    if !node.insert(page, slot, entry) {
        return Err(Error::Corrupt);
    }
    let block = reference.block;
    let (mut left, mut right) = node.write_changed(blocks, block, allocation, page, extra)?;
    while depth > 0
        invariant
            depth <= MAX_HEIGHT,
            old(blocks).known().subset_of(blocks.known()),
            blocks.known().contains(left.value.reference.view()),
            right matches Some(right) ==> blocks.known().contains(right.value.reference.view()),
        decreases depth,
    {
        depth -= 1;
        let step = path[depth];
        node = Node::load(blocks, allocation.tail(), step.reference, None, page)?;
        let ordered = step.slot < node.count && node.replace(page, step.slot, left)
            && match right {
            Some(right) => node.insert(page, step.slot + 1, right),
            None => true,
        };
        if !ordered {
            return Err(Error::Corrupt);
        }
        let block = step.reference.block;
        let changed = node.write_changed(blocks, block, allocation, page, extra)?;
        left = changed.0;
        right = changed.1;
    }
    let Some(right) = right else {
        return Ok(left.value.reference);
    };
    if usize::from(node.level) + 1 >= MAX_HEIGHT {
        return Err(Error::Capacity);
    }
    let mut above = Node { level: node.level + 1, count: 0 };
    if !above.insert(page, 0, left) || !above.insert(page, 1, right) {
        return Err(Error::Corrupt);
    }
    let block = allocation.take(1).ok_or(Error::Capacity)?;
    Ok(above.write(blocks, block, page)?.value.reference)
}

} // verus!
