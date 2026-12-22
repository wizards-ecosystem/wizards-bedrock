use vstd::prelude::verus;
#[cfg(verus_only)]
use vstd::prelude::*;

use crate::nested::Level;

verus! {

pub open spec fn bit_set(word: u64, bit: u64) -> bool {
    (word >> bit) & 1 == 1
}

// The frame an entry built from `address` names.
pub open spec fn frame(address: u64) -> u64 {
    address & 0x000f_ffff_ffff_f000
}

impl Level {
    pub open spec fn depth(self) -> int {
        match self {
            Level::Page => 0,
            Level::Table => 1,
            Level::Directory => 2,
            Level::Root => 3,
        }
    }

    pub open spec fn spec_index(self, address: u64) -> int {
        ((address >> ((12 + 9 * self.depth()) as u64)) & 511) as int
    }
}

pub proof fn lemma_index(address: u64, shift: u32)
    requires
        shift <= 39,
    ensures
        (address >> shift) as usize & 511 == (address >> (shift as u64)) & 511,
        (address >> shift) as usize & 511 < 512,
{
    let shifted = address >> shift;
    assert(shift <= 39 ==> address >> shift == address >> (shift as u64)) by (bit_vector);
    assert(shifted & 511 < 512) by (bit_vector);
    assert(shifted as usize & 511 == shifted & 511) by (bit_vector);
}

// Two guest addresses below 64 GiB that take the same entry at every level lie on one page, so
// changing one page's entries changes no other page.
pub proof fn lemma_walks_are_distinct(one: u64, other: u64)
    requires
        one < 0x10_0000_0000,
        other < 0x10_0000_0000,
        forall|level: Level| #[trigger] level.spec_index(one) == level.spec_index(other),
    ensures
        one >> 12 == other >> 12,
{
    assert(Level::Page.spec_index(one) == Level::Page.spec_index(other));
    assert(Level::Table.spec_index(one) == Level::Table.spec_index(other));
    assert(Level::Directory.spec_index(one) == Level::Directory.spec_index(other));
    assert(one < 0x10_0000_0000 && other < 0x10_0000_0000
        && (one >> 12) & 511 == (other >> 12) & 511
        && (one >> 21) & 511 == (other >> 21) & 511
        && (one >> 30) & 511 == (other >> 30) & 511
        ==> one >> 12 == other >> 12) by (bit_vector);
}

// What the processor accepts at an entry with these controls: protected paged long mode with
// caching on and errors reported natively.
pub open spec fn enterable_cr0(value: u64) -> bool {
    &&& value & 0x8000_0031 == 0x8000_0031
    &&& value & !0x8005_003f == 0
}

// Physical address extension, machine checks and VMX on, and nothing outside what a guest may set.
pub open spec fn enterable_cr4(value: u64) -> bool {
    &&& value & 0x2060 == 0x2060
    &&& value & !0x31_2fff == 0
}

pub open spec fn enterable_efer(value: u64) -> bool {
    &&& value & 0x500 == 0x500
    &&& value & !0xd01 == 0
}

pub open spec fn canonical(value: u64) -> bool {
    value >> 47 == 0 || value >> 47 == 0x1_ffff
}

pub open spec fn byte(value: u64, at: u64) -> u64 {
    (value >> ((8 * at) as u64)) & 0xff
}

pub open spec fn memory_type(kind: u64) -> bool {
    kind == 0 || kind == 1 || 4 <= kind <= 7
}

pub open spec fn page_attributes(value: u64) -> bool {
    forall|at: u64| at < 8 ==> memory_type(#[trigger] byte(value, at))
}

// What the processor loads for the guest without failing the entry.
pub open spec fn loadable(index: u32, value: u64) -> bool {
    &&& index == 0xc000_0082 || index == 0xc000_0083 ==> canonical(value)
    &&& index == 0xc000_0084 || index == 0xc000_0103 ==> value < 0x1_0000_0000
}

pub proof fn lemma_high_half(value: u64)
    ensures
        (value >> 32 == 0) == (value < 0x1_0000_0000),
{
    assert((value >> 32 == 0) == (value < 0x1_0000_0000)) by (bit_vector);
}

// The registers a guest reaches with no exit: SYSENTER and the segment bases both ways, and reads
// of the syscall registers and the processor number.
pub open spec fn passes(index: u32, writes: bool) -> bool {
    ||| 0x174 <= index <= 0x176
    ||| 0xc000_0100 <= index <= 0xc000_0102
    ||| !writes && (0xc000_0081 <= index <= 0xc000_0084 || index == 0xc000_0103)
}

// The register whose access `bit` of the bitmap's `word` intercepts.
pub open spec fn register(word: usize, bit: u64) -> u32 {
    let base = if word % 256 >= 128 { 0xc000_0000int } else { 0 };
    (base + (word % 128) * 64 + bit) as u32
}

pub open spec fn among(list: Seq<u32>, through: int, index: u32) -> bool {
    exists|i: int| 0 <= i < through && #[trigger] list[i] == index
}

pub proof fn lemma_all_set()
    ensures
        forall|bit: u64| bit < 64 ==> #[trigger] bit_set(u64::MAX, bit),
{
    assert forall|bit: u64| bit < 64 implies #[trigger] bit_set(u64::MAX, bit) by {
        assert(bit < 64 ==> (0xffff_ffff_ffff_ffffu64 >> bit) & 1 == 1) by (bit_vector);
    }
}

pub proof fn lemma_and(one: u64, other: u64)
    ensures
        forall|bit: u64| bit < 64 ==> #[trigger] bit_set(one & other, bit)
            == (bit_set(one, bit) && bit_set(other, bit)),
{
    assert forall|bit: u64| bit < 64 implies #[trigger] bit_set(one & other, bit)
        == (bit_set(one, bit) && bit_set(other, bit)) by {
        assert(bit < 64 ==> (((one & other) >> bit) & 1 == 1)
            == ((one >> bit) & 1 == 1 && (other >> bit) & 1 == 1)) by (bit_vector);
    }
}

pub proof fn lemma_all_but(clear: u64)
    requires
        clear < 64,
    ensures
        forall|bit: u64| bit < 64 ==> #[trigger] bit_set(!(1u64 << clear), bit) == (bit != clear),
{
    assert forall|bit: u64| bit < 64 implies #[trigger] bit_set(!(1u64 << clear), bit)
        == (bit != clear) by {
        assert(bit < 64 && clear < 64 ==> ((!(1u64 << clear) >> bit) & 1 == 1) == (bit != clear))
            by (bit_vector);
    }
}

pub proof fn lemma_register(index: u32)
    requires
        index < 0x2000 || 0xc000_0000 <= index < 0xc000_2000,
    ensures
        index & 0x1fff == if index < 0x2000 { index as int } else { index - 0xc000_0000 },
{
    assert(index < 0x2000 ==> index & 0x1fff == index) by (bit_vector);
    assert(0xc000_0000 <= index && index < 0xc000_2000 ==> index & 0x1fff == index - 0xc000_0000)
        by (bit_vector);
}

}
