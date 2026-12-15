#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_spec, verus_verify};

#[cfg(verus_only)]
use crate::proof;
use crate::{BLOCK_BYTES, Head, Header};

#[verus_verify]
#[derive(Debug)]
pub struct Corrupt;

#[verus_verify]
#[derive(Debug)]
pub(crate) struct Record {
    pub(crate) header: Header,
    pub(crate) parent: [u8; 32],
    pub(crate) index_hash: [u8; 32],
    pub(crate) seal: [u8; 32],
}

#[verus_verify]
#[derive(Debug)]
pub struct Recovery {
    pub(crate) even: Option<Record>,
    pub(crate) blank: bool,
    pub(crate) blocks: u64,
}

#[verus_verify]
#[derive(Debug)]
pub enum Selection {
    Current {
        head: Head,
        index_hash: [u8; 32],
        seal: [u8; 32],
    },
    Initial(Initial),
}

verus! {

pub const MAGIC: [u8; 8] = *b"WZIMG001";

pub const CHECKSUM: usize = BLOCK_BYTES - 32;

fn zero_padding(block: &[u8; BLOCK_BYTES], start: usize) -> (r: bool)
    requires
        start <= CHECKSUM,
    ensures
        r == proof::zero_padding(block, start),
{
    let mut i = start;
    while i < CHECKSUM
        invariant
            start <= i <= CHECKSUM,
            forall|j: int| start <= j < i ==> #[trigger] block@[j] == 0,
        decreases
            CHECKSUM - i,
    {
        if block[i] != 0 {
            return false;
        }
        i += 1;
    }
    true
}

}

#[verus_spec(r =>
    requires at + N <= BLOCK_BYTES,
    ensures r@ == block@[at as int..at + N],
)]
fn field<const N: usize>(block: &[u8; BLOCK_BYTES], at: usize) -> [u8; N] {
    let mut bytes = [0; N];
    bytes.copy_from_slice(&block[at..at + N]);
    bytes
}

#[verus_verify]
impl Record {
    #[verus_spec(r =>
        ensures
            r.is_err() == (proof::intact(block, seal) && !proof::admissible(block, slot, blocks)),
            r matches Ok(root) ==> proof::represents(root, block, seal),
    )]
    fn decode(
        block: &[u8; BLOCK_BYTES],
        seal: [u8; 32],
        slot: u64,
        blocks: u64,
    ) -> Result<Option<Self>, Corrupt> {
        use vstd::bytes::u64_from_le_bytes;
        if field::<32>(block, CHECKSUM) != seal {
            return Ok(None);
        }
        let generation = u64_from_le_bytes(&block[8..16]);
        let extent = u64_from_le_bytes(&block[16..24]);
        let tail = u64_from_le_bytes(&block[24..32]);
        let parent = field::<32>(block, 64);
        let index = u64_from_le_bytes(&block[96..104]);
        let index_hash = field::<32>(block, 104);
        if field::<8>(block, 0) != MAGIC
            || generation % 2 != slot
            || extent != blocks
            || tail > extent
            || (index == 0 && index_hash != [0; 32])
            || (generation == 1 && parent != [0; 32])
            || !zero_padding(block, 136)
        {
            return Err(Corrupt);
        }
        Ok(Some(Self {
            header: Header {
                generation,
                owner: field(block, 32),
                tail,
                index,
            },
            parent,
            index_hash,
            seal,
        }))
    }
}

#[verus_verify]
impl Recovery {
    #[verus_spec(r =>
        ensures
            r.is_err() == (proof::intact(block, seal) && !proof::admissible(block, 0, blocks)),
            r matches Ok(first) ==> proof::begins_recovery(first, block, seal, blocks),
    )]
    pub fn even(block: &[u8; BLOCK_BYTES], seal: [u8; 32], blocks: u64) -> Result<Self, Corrupt> {
        Ok(Self {
            even: Record::decode(block, seal, 0, blocks)?,
            blank: *block == [0; BLOCK_BYTES],
            blocks,
        })
    }

    #[verus_spec(r => ensures proof::finished_recovery(*self, block, seal, r))]
    pub fn odd(&self, block: &[u8; BLOCK_BYTES], seal: [u8; 32]) -> Result<Selection, Corrupt> {
        let odd = Record::decode(block, seal, 1, self.blocks)?;
        let (current, previous) = match (&self.even, &odd) {
            (Some(a), Some(b)) if a.header.generation > b.header.generation => (a, Some(b)),
            (Some(a), Some(b)) => (b, Some(a)),
            (Some(root), None) | (None, Some(root)) => (root, None),
            (None, None) => {
                if !self.blank || !zero_padding(block, 64) {
                    return Err(Corrupt);
                }
                return Ok(Selection::Initial(Initial {
                    header: field(block, 0),
                    seal: field(block, CHECKSUM),
                }));
            }
        };
        let old = if let Some(record) = previous {
            if current.parent != record.seal {
                return Err(Corrupt);
            }
            Some(record.header)
        } else {
            None
        };
        Ok(Selection::Current {
            head: current.header.recover(old).ok_or(Corrupt)?,
            index_hash: current.index_hash,
            seal: current.seal,
        })
    }
}

#[verus_verify]
#[derive(Debug)]
pub struct Initial {
    pub(crate) header: [u8; 64],
    pub(crate) seal: [u8; 32],
}

#[verus_verify]
impl Initial {
    #[verus_spec(r => ensures r == proof::blank(*self))]
    pub fn blank(&self) -> bool {
        self.header == [0; 64] && self.seal == [0; 32]
    }

    #[verus_spec(r => ensures r == proof::initial_matches(*self, expected))]
    pub fn matches(&self, expected: &[u8; BLOCK_BYTES]) -> bool {
        self.blank()
            || (self.header == field::<64>(expected, 0) && self.seal == [0; 32])
            || (self.header == [0; 64] && self.seal == field::<32>(expected, CHECKSUM))
    }
}
