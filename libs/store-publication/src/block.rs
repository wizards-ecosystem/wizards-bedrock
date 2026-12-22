use vstd::bytes::u64_from_le_bytes;
#[cfg(verus_only)]
use vstd::bytes::{
    lemma_auto_spec_u64_to_from_le_bytes, spec_u64_from_le_bytes, spec_u64_to_le_bytes,
    spec_u64_to_le_bytes_to_open,
};
#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_verify};

use crate::{BLOCK_BYTES, FIRST_BLOCK};

pub type Block = [u8; BLOCK_BYTES];
pub type Digest = [u8; 32];

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Error {
    Io,
    Corrupt,
    Capacity,
    Unclaimed,
    WrongOwner,
    NotFound,
    Bounds,
    DigestMismatch,
}

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reference {
    pub block: u64,
    pub hash: Digest,
}

verus! {

pub(crate) const HEADER: usize = 16;

#[cfg(verus_only)]
#[allow(missing_debug_implementations)]
pub ghost struct Name {
    pub block: u64,
    pub hash: Seq<u8>,
}

#[cfg(verus_only)]
impl Name {
    pub open spec fn empty() -> Name {
        Name { block: 0, hash: Seq::new(32, |_: int| 0u8) }
    }

    // A parent may name nothing, or a block that something verified named before.
    pub open spec fn settled(self, known: Set<Name>) -> bool {
        self == Self::empty() || known.contains(self)
    }
}

pub open spec fn number_at(bytes: Seq<u8>, at: int) -> u64 {
    spec_u64_from_le_bytes(bytes.subrange(at, at + 8))
}

pub open spec fn name_at(bytes: Seq<u8>, at: int) -> Name {
    Name { block: number_at(bytes, at), hash: bytes.subrange(at + 8, at + 40) }
}

pub open spec fn splice(bytes: Seq<u8>, at: int, into: Seq<u8>) -> Seq<u8> {
    bytes.take(at) + into + bytes.skip(at + into.len())
}

// What entry `slot` of a manifest or index page names.
pub open spec fn named(page: Seq<u8>, slot: int) -> Name {
    if page.take(8) == crate::manifest::MAGIC@ {
        name_at(page, 16 + 40 * slot)
    } else {
        name_at(page, 16 + 81 * slot + 33)
    }
}

pub open spec fn names_settled(page: Seq<u8>, known: Set<Name>) -> bool {
    forall|slot: int| 0 <= slot < page[9] ==> (#[trigger] named(page, slot)).settled(known)
}

pub trait Blocks {
    // What a verified page named, and every block written or verified through this value.
    spec fn known(&self) -> Set<Name>;

    spec fn hash(bytes: Seq<u8>) -> Seq<u8>;

    fn digest(&self, data: &Block) -> (r: Digest)
        ensures
            r@ == Self::hash(data@),
    ;

    fn read(&mut self, block: u64, into: &mut Block) -> (r: Result<(), Error>)
        ensures
            final(self).known() == old(self).known(),
    ;

    // Refuses a page whose bytes do not hash to the reference.
    fn load(&mut self, reference: Reference, into: &mut Block) -> (r: Result<(), Error>)
        ensures
            old(self).known().subset_of(final(self).known()),
            r is Ok ==> {
                &&& final(self).known().contains(reference.view())
                &&& names_settled(final(into)@, final(self).known())
            },
    ;

    fn write(&mut self, block: u64, data: &Block) -> (r: Result<(), Error>)
        ensures
            old(self).known().subset_of(final(self).known()),
            r is Ok ==> final(self).known().contains(Name { block, hash: Self::hash(data@) }),
    ;
}

impl Reference {
    pub open spec fn view(&self) -> Name {
        Name { block: self.block, hash: self.hash@ }
    }

    pub exec const EMPTY: Self
        ensures
            Self::EMPTY.view() == Name::empty(),
    {
        let r = Self { block: 0, hash: [0; 32] };
        assert(r.hash@ =~= Name::empty().hash);
        r
    }

    pub const fn present(self, tail: u64) -> (r: bool)
        ensures
            r == (FIRST_BLOCK <= self.block < tail),
    {
        FIRST_BLOCK <= self.block && self.block < tail
    }

    pub fn is_empty(self) -> (r: bool)
        ensures
            r == (self.view() == Name::empty()),
    {
        let r = self.block == 0 && self.hash == [0; 32];
        assert(r ==> self.hash@ =~= Name::empty().hash);
        r
    }

    pub fn decode(bytes: &Block, at: usize) -> (r: Self)
        requires
            at + 40 <= BLOCK_BYTES,
        ensures
            r.view() == name_at(bytes@, at as int),
    {
        let mut hash = [0; 32];
        hash.copy_from_slice(&bytes[at + 8..at + 40]);
        Self { block: number(bytes, at), hash }
    }

    pub(crate) fn encode(self, into: &mut Block, at: usize)
        requires
            at + 40 <= BLOCK_BYTES,
        ensures
            name_at(final(into)@, at as int) == self.view(),
            final(into)@.take(at as int) == old(into)@.take(at as int),
            final(into)@.skip(at + 40) == old(into)@.skip(at + 40),
    {
        put_number(into, at, self.block);
        let ghost before = into@;
        put(into, at + 8, &self.hash);
        proof {
            assert(into@.subrange(at as int, at + 8) =~= before.subrange(at as int, at + 8));
            assert(into@.subrange(at + 8, at + 40) =~= self.hash@);
            assert(into@.take(at as int) =~= before.take(at as int));
            assert(before.take(at as int) =~= old(into)@.take(at as int));
            assert(into@.skip(at + 40) =~= before.skip(at + 8).skip(32));
            assert(old(into)@.skip(at + 40) =~= old(into)@.skip(at + 8).skip(32));
            assert(before.skip(at + 8) =~= old(into)@.skip(at + 8));
        };
    }
}

pub(crate) fn put(into: &mut Block, at: usize, bytes: &[u8])
    requires
        at + bytes.len() <= BLOCK_BYTES,
    ensures
        final(into)@ == splice(old(into)@, at as int, bytes@),
{
    into[at..at + bytes.len()].copy_from_slice(bytes);
    assert(into@ =~= splice(old(into)@, at as int, bytes@));
}

pub(crate) fn number(bytes: &Block, at: usize) -> (r: u64)
    requires
        at + 8 <= BLOCK_BYTES,
    ensures
        r == number_at(bytes@, at as int),
{
    u64_from_le_bytes(&bytes[at..at + 8])
}

pub(crate) fn put_number(into: &mut Block, at: usize, number: u64)
    requires
        at + 8 <= BLOCK_BYTES,
    ensures
        final(into)@ == splice(old(into)@, at as int, spec_u64_to_le_bytes(number)),
        spec_u64_to_le_bytes(number).len() == 8,
        number_at(final(into)@, at as int) == number,
{
    let encoded = [
        number as u8,
        (number >> 8) as u8,
        (number >> 16) as u8,
        (number >> 24) as u8,
        (number >> 32) as u8,
        (number >> 40) as u8,
        (number >> 48) as u8,
        (number >> 56) as u8,
    ];
    put(into, at, &encoded);
    proof {
        spec_u64_to_le_bytes_to_open(number);
        lemma_auto_spec_u64_to_from_le_bytes();
        assert(number as u8 == (number & 0xff) as u8
            && (number >> 8) as u8 == ((number >> 8) & 0xff) as u8
            && (number >> 16) as u8 == ((number >> 16) & 0xff) as u8
            && (number >> 24) as u8 == ((number >> 24) & 0xff) as u8
            && (number >> 32) as u8 == ((number >> 32) & 0xff) as u8
            && (number >> 40) as u8 == ((number >> 40) & 0xff) as u8
            && (number >> 48) as u8 == ((number >> 48) & 0xff) as u8
            && (number >> 56) as u8 == ((number >> 56) & 0xff) as u8) by (bit_vector);
        assert(encoded@ =~= spec_u64_to_le_bytes(number));
        assert(into@.subrange(at as int, at + 8) =~= encoded@);
    };
}

pub(crate) fn zero_from(data: &Block, start: usize) -> (r: bool)
    requires
        start <= BLOCK_BYTES,
{
    let mut i = start;
    while i < BLOCK_BYTES
        invariant
            i <= BLOCK_BYTES,
        decreases BLOCK_BYTES - i,
    {
        if data[i] != 0 {
            return false;
        }
        i += 1;
    }
    true
}

pub(crate) fn has_magic(data: &Block, magic: [u8; 8]) -> (r: bool)
    ensures
        r == (data@.take(8) == magic@),
{
    let mut found = [0u8; 8];
    found.copy_from_slice(&data[..8]);
    assert(data@.take(8) =~= found@);
    let r = found == magic;
    assert(r ==> found@ =~= magic@);
    r
}

// Heads a page of `count` entries that ends at `end` and clears the rest of its block.
pub(crate) fn head(data: &mut Block, magic: [u8; 8], level: u8, count: u8, end: usize)
    requires
        HEADER <= end <= BLOCK_BYTES,
    ensures
        final(data)@.take(8) == magic@,
        final(data)@[9] == count,
        final(data)@.subrange(16, end as int) == old(data)@.subrange(16, end as int),
{
    put(data, 0, &magic);
    data[8] = level;
    data[9] = count;
    let mut i = 10;
    while i < HEADER
        invariant
            10 <= i <= HEADER <= end <= BLOCK_BYTES,
            data@.take(8) == magic@,
            data@[9] == count,
            data@.subrange(16, end as int) == old(data)@.subrange(16, end as int),
        decreases HEADER - i,
    {
        data[i] = 0;
        assert(data@.take(8) =~= magic@);
        assert(data@.subrange(16, end as int) =~= old(data)@.subrange(16, end as int));
        i += 1;
    }
    i = end;
    while i < BLOCK_BYTES
        invariant
            HEADER <= end <= i <= BLOCK_BYTES,
            data@.take(8) == magic@,
            data@[9] == count,
            data@.subrange(16, end as int) == old(data)@.subrange(16, end as int),
        decreases BLOCK_BYTES - i,
    {
        data[i] = 0;
        assert(data@.take(8) =~= magic@);
        assert(data@.subrange(16, end as int) =~= old(data)@.subrange(16, end as int));
        i += 1;
    }
}

// The only way a manifest or index page reaches the medium.
pub(crate) fn write_page<B: Blocks>(blocks: &mut B, block: u64, data: &Block) -> (r: Result<
    Reference,
    Error,
>)
    requires
        names_settled(data@, old(blocks).known()),
    ensures
        old(blocks).known().subset_of(final(blocks).known()),
        r matches Ok(reference) ==> {
            &&& reference.block == block
            &&& final(blocks).known().contains(reference.view())
        },
{
    let hash = blocks.digest(data);
    blocks.write(block, data)?;
    Ok(Reference { block, hash })
}

} // verus!
