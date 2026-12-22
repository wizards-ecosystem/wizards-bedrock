use native_abi::guest::MAX_RAM;

pub const PAGE_BYTES: u64 = 4096;
pub const ENTRIES: usize = 512;

const READ: u64 = 1 << 0;
const WRITE: u64 = 1 << 1;
const EXECUTE: u64 = 1 << 2;
const WRITE_BACK: u64 = 6 << 3;
const IGNORE_GUEST_TYPE: u64 = 1 << 6;
// The processor ignores this bit.
const SHARED: u64 = 1 << 52;
const ADDRESS: u64 = 0x000f_ffff_ffff_f000;

const _: () = assert!(
    MAX_RAM <= PAGE_BYTES << 27,
    "guest RAM is reached through the first entry of the root"
);

// One entry of a nested table at any level. An owned entry's frame belongs to the guest alone; a
// shared one belongs to the image the guest started from and admits no write anywhere below it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Entry(u64);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum State {
    Absent,
    Owned(u64),
    Shared(u64),
}

impl Entry {
    pub const ABSENT: Self = Self(0);

    pub const fn table(address: u64) -> Self {
        Self(address & ADDRESS | READ | WRITE | EXECUTE)
    }

    pub const fn page(address: u64) -> Self {
        Self(address & ADDRESS | READ | WRITE | EXECUTE | WRITE_BACK | IGNORE_GUEST_TYPE)
    }

    #[must_use]
    pub const fn shared(self) -> Self {
        if self.0 == 0 {
            self
        } else {
            Self(self.0 & !WRITE | SHARED)
        }
    }

    pub const fn from_bits(bits: u64) -> Self {
        Self(bits)
    }

    pub const fn bits(self) -> u64 {
        self.0
    }

    pub const fn state(self) -> State {
        let address = self.0 & ADDRESS;
        if self.0 & READ == 0 {
            State::Absent
        } else if self.0 & SHARED != 0 {
            State::Shared(address)
        } else {
            State::Owned(address)
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub enum Level {
    Page,
    Table,
    Directory,
    Root,
}

impl Level {
    pub const fn below(self) -> Option<Self> {
        match self {
            Self::Root => Some(Self::Directory),
            Self::Directory => Some(Self::Table),
            Self::Table => Some(Self::Page),
            Self::Page => None,
        }
    }

    const fn shift(self) -> u32 {
        12 + 9 * self as u32
    }

    // The guest bytes one entry covers.
    pub const fn span(self) -> u64 {
        1 << self.shift()
    }

    pub const fn index(self, address: u64) -> usize {
        (address >> self.shift()) as usize & (ENTRIES - 1)
    }
}

// Write-back walks of four levels, with accessed and dirty bits off.
pub const fn pointer(root: u64) -> u64 {
    root & ADDRESS | 3 << 3 | 6
}
