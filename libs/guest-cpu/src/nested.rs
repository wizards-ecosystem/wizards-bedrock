use native_abi::guest::MAX_RAM;
#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

#[cfg(verus_only)]
use crate::proof;

#[verus_verify]
pub const PAGE_BYTES: u64 = 4096;
#[verus_verify]
pub const ENTRIES: usize = 512;

#[verus_verify]
const READ: u64 = 1 << 0;
#[verus_verify]
const WRITE: u64 = 1 << 1;
#[verus_verify]
const EXECUTE: u64 = 1 << 2;
#[verus_verify]
const WRITE_BACK: u64 = 6 << 3;
#[verus_verify]
const IGNORE_GUEST_TYPE: u64 = 1 << 6;
// The processor ignores the next two bits.
#[verus_verify]
const SHARED: u64 = 1 << 52;
#[verus_verify]
const DEVICE: u64 = 1 << 53;
#[verus_verify]
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

#[cfg_attr(verus_only, verifier::external)]
const _: () = assert!(
    MAX_RAM <= PAGE_BYTES << 27,
    "guest RAM is reached through the first entry of the root"
);

// One entry of a nested table at any level. An owned entry's frame belongs to the guest alone; a
// shared one belongs to the image the guest started from and admits no write anywhere below it. A
// device entry names registers, not memory.
#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Entry(u64);

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Absent,
    Owned(u64),
    Shared(u64),
    Device,
}

verus! {

impl Entry {
    pub closed spec fn spec_bits(self) -> u64 {
        self.0
    }

    pub closed spec fn writable(self) -> bool {
        self.0 & WRITE != 0
    }

    pub closed spec fn spec_state(self) -> State {
        let address = self.0 & ADDRESS;
        if self.0 & READ == 0 {
            State::Absent
        } else if self.0 & DEVICE != 0 {
            State::Device
        } else if self.0 & SHARED != 0 {
            State::Shared(address)
        } else {
            State::Owned(address)
        }
    }
}

proof fn lemma_bits()
    ensures
        READ == 1,
        WRITE == 2,
        EXECUTE == 4,
        WRITE_BACK == 0x30,
        IGNORE_GUEST_TYPE == 0x40,
        READ | WRITE | EXECUTE == 7,
        SHARED == 0x0010_0000_0000_0000,
        DEVICE == 0x0020_0000_0000_0000,
{
    assert(1u64 << 0 == 1 && 1u64 << 1 == 2 && 1u64 << 2 == 4 && 6u64 << 3 == 0x30
        && 1u64 << 6 == 0x40 && 1u64 | 2 | 4 == 7 && 1u64 << 52 == 0x0010_0000_0000_0000
        && 1u64 << 53 == 0x0020_0000_0000_0000) by (bit_vector);
}

proof fn lemma_entry(address: u64)
    ensures
        Entry((address & ADDRESS) | READ | WRITE | EXECUTE).spec_state()
            == State::Owned(proof::frame(address)),
        Entry((address & ADDRESS) | READ | WRITE | EXECUTE | WRITE_BACK | IGNORE_GUEST_TYPE)
            .spec_state() == State::Owned(proof::frame(address)),
        (address & ADDRESS) | READ | WRITE | EXECUTE == proof::frame(address) | 0x7,
        (address & ADDRESS) | READ | WRITE | EXECUTE | WRITE_BACK | IGNORE_GUEST_TYPE
            == proof::frame(address) | 0x77,
{
    lemma_bits();
    let kept = address & 0x000f_ffff_ffff_f000;
    assert(kept == address & 0x000f_ffff_ffff_f000 ==> {
        &&& kept | 1 | 2 | 4 == kept | 0x7
        &&& kept | 1 | 2 | 4 | 0x30 | 0x40 == kept | 0x77
        &&& (kept | 1 | 2 | 4) & 1 == 1
        &&& (kept | 1 | 2 | 4) & 0x0010_0000_0000_0000 == 0
        &&& (kept | 1 | 2 | 4) & 0x0020_0000_0000_0000 == 0
        &&& (kept | 1 | 2 | 4) & 0x000f_ffff_ffff_f000 == kept
        &&& (kept | 1 | 2 | 4 | 0x30 | 0x40) & 1 == 1
        &&& (kept | 1 | 2 | 4 | 0x30 | 0x40) & 0x0010_0000_0000_0000 == 0
        &&& (kept | 1 | 2 | 4 | 0x30 | 0x40) & 0x0020_0000_0000_0000 == 0
        &&& (kept | 1 | 2 | 4 | 0x30 | 0x40) & 0x000f_ffff_ffff_f000 == kept
    }) by (bit_vector);
}

proof fn lemma_device(address: u64)
    ensures
        ({
            let entry = Entry((address & ADDRESS) | READ | WRITE | IGNORE_GUEST_TYPE | DEVICE);
            &&& entry.spec_state() == State::Device
            &&& entry.0 == proof::frame(address) | 0x0020_0000_0000_0043
            &&& entry.0 & EXECUTE == 0
        }),
{
    lemma_bits();
    let kept = address & 0x000f_ffff_ffff_f000;
    assert(kept == address & 0x000f_ffff_ffff_f000 ==> {
        &&& kept | 1 | 2 | 0x40 | 0x0020_0000_0000_0000 == kept | 0x0020_0000_0000_0043
        &&& (kept | 1 | 2 | 0x40 | 0x0020_0000_0000_0000) & 1 == 1
        &&& (kept | 1 | 2 | 0x40 | 0x0020_0000_0000_0000) & 0x0020_0000_0000_0000 != 0
        &&& (kept | 1 | 2 | 0x40 | 0x0020_0000_0000_0000) & 4 == 0
    }) by (bit_vector);
}

proof fn lemma_shared(bits: u64)
    ensures
        !Entry(0).writable(),
        Entry(0).spec_state() == State::Absent,
        ({
            let shared = Entry((bits & !WRITE) | SHARED);
            &&& !shared.writable()
            &&& Entry(bits).spec_state() matches State::Owned(address)
                ==> shared.spec_state() == State::Shared(address)
            &&& Entry(bits).spec_state() matches State::Shared(address)
                ==> shared.spec_state() == State::Shared(address)
        }),
{
    lemma_bits();
    assert({
        let shared = (bits & !2) | 0x0010_0000_0000_0000;
        &&& 0u64 & 2 == 0
        &&& 0u64 & 1 == 0
        &&& shared & 2 == 0
        &&& shared & 1 == bits & 1
        &&& shared & 0x0010_0000_0000_0000 != 0
        &&& shared & 0x0020_0000_0000_0000 == bits & 0x0020_0000_0000_0000
        &&& shared & 0x000f_ffff_ffff_f000 == bits & 0x000f_ffff_ffff_f000
    }) by (bit_vector);
}

}

#[cfg_attr(verus_only, verifier::external)]
impl Entry {
    pub const ABSENT: Self = Self(0);
}

#[verus_verify]
impl Entry {
    #[verus_spec(r => ensures
        r.spec_state() == State::Owned(proof::frame(address)),
        r.spec_bits() == proof::frame(address) | 0x7,
    )]
    pub const fn table(address: u64) -> Self {
        proof! {
            lemma_entry(address);
        }
        Self(address & ADDRESS | READ | WRITE | EXECUTE)
    }

    #[verus_spec(r => ensures
        r.spec_state() == State::Owned(proof::frame(address)),
        r.spec_bits() == proof::frame(address) | 0x77,
    )]
    pub const fn page(address: u64) -> Self {
        proof! {
            lemma_entry(address);
        }
        Self(address & ADDRESS | READ | WRITE | EXECUTE | WRITE_BACK | IGNORE_GUEST_TYPE)
    }

    // Uncacheable whatever the guest's own tables say, and never executable.
    #[verus_spec(r => ensures
        r.spec_state() == State::Device,
        r.spec_bits() == proof::frame(address) | 0x0020_0000_0000_0043,
        r.spec_bits() & 4 == 0,
    )]
    pub const fn device(address: u64) -> Self {
        proof! {
            lemma_device(address);
        }
        Self(address & ADDRESS | READ | WRITE | IGNORE_GUEST_TYPE | DEVICE)
    }

    #[verus_spec(r => ensures
        !r.writable(),
        self.spec_state() matches State::Owned(address) ==> r.spec_state() == State::Shared(address),
        self.spec_state() matches State::Shared(address) ==> r.spec_state() == State::Shared(address),
        self.spec_bits() == 0 ==> r == self,
    )]
    #[must_use]
    pub const fn shared(self) -> Self {
        proof! {
            lemma_shared(self.0);
        }
        if self.0 == 0 {
            self
        } else {
            Self(self.0 & !WRITE | SHARED)
        }
    }

    #[verus_spec(r => ensures r.spec_bits() == bits)]
    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    #[verus_spec(r => ensures r == self.spec_bits())]
    pub const fn bits(self) -> u64 {
        self.0
    }

    #[verus_spec(r => ensures r == self.spec_state())]
    pub const fn state(self) -> State {
        let address = self.0 & ADDRESS;
        if self.0 & READ == 0 {
            State::Absent
        } else if self.0 & DEVICE != 0 {
            State::Device
        } else if self.0 & SHARED != 0 {
            State::Shared(address)
        } else {
            State::Owned(address)
        }
    }
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Page,
    Table,
    Directory,
    Root,
}

#[verus_verify]
impl Level {
    #[verus_spec(r => ensures
        r is None <==> self is Page,
        r matches Some(below) ==> below.depth() + 1 == self.depth(),
    )]
    pub const fn below(self) -> Option<Self> {
        match self {
            Self::Root => Some(Self::Directory),
            Self::Directory => Some(Self::Table),
            Self::Table => Some(Self::Page),
            Self::Page => None,
        }
    }

    #[verus_spec(r => ensures r == 12 + 9 * self.depth())]
    const fn shift(self) -> u32 {
        12 + 9 * self as u32
    }

    // The guest bytes one entry covers.
    #[verus_spec(r => ensures r == 1u64 << (12 + 9 * self.depth()) as u64)]
    pub const fn span(self) -> u64 {
        1 << self.shift()
    }

    #[verus_spec(r => ensures r < ENTRIES, r == self.spec_index(address))]
    pub const fn index(self, address: u64) -> usize {
        proof! {
            proof::lemma_index(address, (12 + 9 * self.depth()) as u32);
        }
        (address >> self.shift()) as usize & (ENTRIES - 1)
    }
}

// Write-back walks of four levels, with accessed and dirty bits off.
#[verus_spec(r => ensures r == proof::frame(root) | 0x1e)]
pub const fn pointer(root: u64) -> u64 {
    proof! {
        assert(3u64 << 3 == 0x18) by (bit_vector);
        assert(root & 0x000f_ffff_ffff_f000 | 0x18 | 6 == root & 0x000f_ffff_ffff_f000 | 0x1e)
            by (bit_vector);
    }
    root & ADDRESS | 3 << 3 | 6
}
