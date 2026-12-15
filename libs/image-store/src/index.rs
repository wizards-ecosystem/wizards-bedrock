use bedrock_sha256::digest;

use crate::{Allocation, BLOCK_BYTES, Block, Digest, Error, Medium, Reference, number, put_number};

const MAGIC: &[u8; 8] = b"WZIDX001";
const HEADER: usize = 16;
const KEY_BYTES: usize = 33;
const ENTRY_BYTES: usize = KEY_BYTES + 40 + 8;
// A node has a spare entry while a split is in preparation.
const MAX_ENTRIES: usize = (BLOCK_BYTES - HEADER) / ENTRY_BYTES - 1;
const MAX_HEIGHT: usize = 16;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(super) struct Key([u8; KEY_BYTES]);

impl Key {
    pub(super) fn image(hash: Digest) -> Self {
        Self::new(0, hash)
    }

    pub(super) fn chunk(hash: Digest) -> Self {
        Self::new(1, hash)
    }

    fn new(kind: u8, hash: Digest) -> Self {
        let mut key = [kind; KEY_BYTES];
        key[1..].copy_from_slice(&hash);
        Self(key)
    }

    fn decode(bytes: &[u8]) -> Self {
        let mut key = [0; KEY_BYTES];
        key.copy_from_slice(&bytes[..KEY_BYTES]);
        Self(key)
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Value {
    pub(super) reference: Reference,
    pub(super) len: u64,
}

#[derive(Clone, Copy, Debug)]
struct Entry {
    key: Key,
    value: Value,
}

impl Entry {
    fn decode(bytes: &[u8]) -> Self {
        Self {
            key: Key::decode(bytes),
            value: Value {
                reference: Reference::decode(&bytes[KEY_BYTES..]),
                len: number(&bytes[KEY_BYTES + 40..]),
            },
        }
    }

    fn encode(self, into: &mut [u8]) {
        into[..KEY_BYTES].copy_from_slice(&self.key.0);
        self.value.reference.encode(&mut into[KEY_BYTES..]);
        put_number(&mut into[KEY_BYTES + 40..], self.value.len);
    }
}

#[derive(Clone, Copy, Debug)]
struct Node {
    level: u8,
    count: usize,
}

impl Node {
    fn load(
        medium: &mut impl Medium,
        tail: u64,
        reference: Reference,
        parent: Option<(u8, Key)>,
        scratch: &mut Block,
    ) -> Result<Self, Error> {
        if !reference.present(tail) {
            return Err(Error::Corrupt);
        }
        reference.load(medium, scratch)?;
        let level = scratch[8];
        let count = usize::from(scratch[9]);
        if &scratch[..8] != MAGIC
            || usize::from(level) >= MAX_HEIGHT
            || !(1..=MAX_ENTRIES).contains(&count)
            || scratch[10..HEADER].iter().any(|&byte| byte != 0)
            || scratch[Self::offset(count)..].iter().any(|&byte| byte != 0)
        {
            return Err(Error::Corrupt);
        }
        let node = Self { level, count };
        let mut previous = None;
        for slot in 0..count {
            let key = Self::key(scratch, slot);
            if key.0[0] > 1 || previous.is_some_and(|last| last >= key) {
                return Err(Error::Corrupt);
            }
            if level != 0 {
                let value = Self::entry(scratch, slot).value;
                if value.len != 0 || !value.reference.present(tail) {
                    return Err(Error::Corrupt);
                }
            }
            previous = Some(key);
        }
        if let Some((parent_level, ceiling)) = parent
            && (level.checked_add(1) != Some(parent_level) || previous != Some(ceiling))
        {
            return Err(Error::Corrupt);
        }
        Ok(node)
    }

    fn offset(slot: usize) -> usize {
        HEADER + slot * ENTRY_BYTES
    }

    fn entry(scratch: &Block, slot: usize) -> Entry {
        let start = Self::offset(slot);
        Entry::decode(&scratch[start..start + ENTRY_BYTES])
    }

    fn key(scratch: &Block, slot: usize) -> Key {
        Key::decode(&scratch[Self::offset(slot)..])
    }

    fn replace(scratch: &mut Block, slot: usize, entry: Entry) {
        let start = Self::offset(slot);
        entry.encode(&mut scratch[start..start + ENTRY_BYTES]);
    }

    fn insert(&mut self, scratch: &mut Block, slot: usize, entry: Entry) {
        let start = Self::offset(slot);
        scratch.copy_within(start..Self::offset(self.count), start + ENTRY_BYTES);
        Self::replace(scratch, slot, entry);
        self.count += 1;
    }

    fn lower_bound(self, scratch: &Block, target: Key) -> usize {
        let (mut start, mut end) = (0, self.count);
        while start < end {
            let middle = start + (end - start) / 2;
            if Self::key(scratch, middle) < target {
                start = middle + 1;
            } else {
                end = middle;
            }
        }
        start
    }

    fn write(
        self,
        medium: &mut impl Medium,
        block: u64,
        scratch: &mut Block,
    ) -> Result<Entry, Error> {
        scratch[..8].copy_from_slice(MAGIC);
        scratch[8] = self.level;
        scratch[9] = self.count as u8;
        scratch[10..HEADER].fill(0);
        scratch[Self::offset(self.count)..].fill(0);
        let hash = digest(scratch);
        medium.write(block, scratch)?;
        Ok(Entry {
            key: Self::key(scratch, self.count - 1),
            value: Value {
                reference: Reference { block, hash },
                len: 0,
            },
        })
    }

    fn write_changed(
        self,
        medium: &mut impl Medium,
        mut block: u64,
        allocation: &mut Allocation,
        scratch: &mut Block,
        extra: &mut Block,
    ) -> Result<(Entry, Option<Entry>), Error> {
        block = allocation.replace(block).ok_or(Error::Capacity)?;
        if self.count <= MAX_ENTRIES {
            return Ok((self.write(medium, block, scratch)?, None));
        }
        let split = self.count / 2;
        let right_block = allocation.take(1).ok_or(Error::Capacity)?;
        extra[HEADER..Self::offset(self.count - split)]
            .copy_from_slice(&scratch[Self::offset(split)..Self::offset(self.count)]);
        let right = Self {
            level: self.level,
            count: self.count - split,
        }
        .write(medium, right_block, extra)?;
        let left = Self {
            level: self.level,
            count: split,
        }
        .write(medium, block, scratch)?;
        Ok((left, Some(right)))
    }
}

pub(super) fn verify_root(
    medium: &mut impl Medium,
    reference: Reference,
    tail: u64,
    scratch: &mut Block,
) -> Result<(), Error> {
    if reference != Reference::EMPTY {
        Node::load(medium, tail, reference, None, scratch)?;
    }
    Ok(())
}

pub(super) fn find(
    medium: &mut impl Medium,
    mut reference: Reference,
    tail: u64,
    target: Key,
    scratch: &mut Block,
) -> Result<Option<Value>, Error> {
    if reference == Reference::EMPTY {
        return Ok(None);
    }
    let mut parent = None;
    loop {
        let node = Node::load(medium, tail, reference, parent, scratch)?;
        let slot = node.lower_bound(scratch, target);
        if slot == node.count {
            return Ok(None);
        }
        let entry = Node::entry(scratch, slot);
        if node.level == 0 {
            return Ok((entry.key == target).then_some(entry.value));
        }
        reference = entry.value.reference;
        parent = Some((node.level, entry.key));
    }
}

#[derive(Clone, Copy, Debug)]
struct Step {
    reference: Reference,
    slot: u8,
}

impl Step {
    const EMPTY: Self = Self {
        reference: Reference::EMPTY,
        slot: 0,
    };
}

pub(super) fn insert(
    medium: &mut impl Medium,
    mut reference: Reference,
    allocation: &mut Allocation,
    (key, value): (Key, Value),
    scratch: &mut Block,
    extra: &mut Block,
) -> Result<Reference, Error> {
    let entry = Entry { key, value };
    if reference == Reference::EMPTY {
        Node::replace(scratch, 0, entry);
        let leaf = Node { level: 0, count: 1 };
        return Ok(leaf
            .write(medium, allocation.take(1).ok_or(Error::Capacity)?, scratch)?
            .value
            .reference);
    }
    let mut path = [Step::EMPTY; MAX_HEIGHT];
    let mut depth = 0;
    let mut parent = None;
    let mut leaf = loop {
        let node = Node::load(medium, allocation.tail(), reference, parent, scratch)?;
        let slot = node.lower_bound(scratch, key);
        if node.level == 0 {
            if slot < node.count && Node::key(scratch, slot) == key {
                return Err(Error::Corrupt);
            }
            let mut leaf = node;
            leaf.insert(scratch, slot, entry);
            break leaf;
        }
        let slot = slot.min(node.count - 1);
        path[depth] = Step {
            reference,
            slot: slot as u8,
        };
        depth += 1;
        let child = Node::entry(scratch, slot);
        reference = child.value.reference;
        parent = Some((node.level, child.key));
    };
    let (mut left, mut right) =
        leaf.write_changed(medium, reference.block, allocation, scratch, extra)?;
    for step in path[..depth].iter().rev() {
        leaf = Node::load(medium, allocation.tail(), step.reference, None, scratch)?;
        let slot = usize::from(step.slot);
        Node::replace(scratch, slot, left);
        if let Some(right) = right {
            leaf.insert(scratch, slot + 1, right);
        }
        (left, right) =
            leaf.write_changed(medium, step.reference.block, allocation, scratch, extra)?;
    }
    let Some(right) = right else {
        return Ok(left.value.reference);
    };
    let level = leaf.level + 1;
    if usize::from(level) >= MAX_HEIGHT {
        return Err(Error::Capacity);
    }
    Node::replace(scratch, 0, left);
    Node::replace(scratch, 1, right);
    let root = Node { level, count: 2 };
    Ok(root
        .write(medium, allocation.take(1).ok_or(Error::Capacity)?, scratch)?
        .value
        .reference)
}
