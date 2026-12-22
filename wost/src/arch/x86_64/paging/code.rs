use core::sync::atomic::{AtomicU8, Ordering};

use stack_layout::ranges_overlap;
use x86_paging::{Flags, Level, PAGE_SIZE};

use super::{
    AddressSpace, AddressSpaceRoots, Flush, MapError, Reach, TableRoot, active_root,
    clear_mapping_slot, is_active, leaf_in,
};
use crate::mm::pool::{self, ArenaId, SEAL_BATCH, SealedFrame};

pub(super) const CODE_WINDOW_START: u64 = 0xffff_ff40_0000_0000;

pub(super) const CODE_WINDOW_END: u64 =
    CODE_WINDOW_START + ARENAS as u64 * PLACES as u64 * PLACE_BYTES;

const ARENAS: usize = pool::capacity() as usize;

const PLACES: u32 = u8::BITS;

// The code's pages and as many that stay unmapped.
const PLACE_BYTES: u64 = 2 * SEAL_BATCH as u64 * PAGE_SIZE;

// Writable nowhere, since the frames are sealed, and out of ring 3's reach.
const CODE_FLAGS: Flags = Flags::PRESENT;

// A bit stays set until no processor can still translate the place.
static TAKEN: [AtomicU8; ARENAS] = [const { AtomicU8::new(0) }; ARENAS];

// One of its arena's own places, so no arena can use up another's.
#[derive(Debug)]
pub(in crate::arch::x86_64) struct CodePlace {
    arena: usize,
    index: u32,
}

impl CodePlace {
    pub(in crate::arch::x86_64) fn take(arena: ArenaId) -> Option<Self> {
        let arena = arena.index() as usize;
        let taken = TAKEN
            .get(arena)?
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |taken| {
                Some(taken | taken.checked_add(1)?)
            })
            .ok()?;
        Some(Self {
            arena,
            index: taken.trailing_ones(),
        })
    }

    const fn base(&self) -> u64 {
        let place = self.arena as u64 * PLACES as u64 + self.index as u64;
        CODE_WINDOW_START + place * PLACE_BYTES
    }
}

impl Drop for CodePlace {
    fn drop(&mut self) {
        TAKEN[self.arena].fetch_and(!(1 << self.index), Ordering::AcqRel);
    }
}

// What ring 0 will run: only `extension::Draft` makes one, from the emitter's own bytes.
#[derive(Debug)]
pub struct SealedCode {
    place: CodePlace,
    frames: [Option<SealedFrame>; SEAL_BATCH],
}

impl SealedCode {
    pub(in crate::arch::x86_64) const fn new(
        place: CodePlace,
        frames: [Option<SealedFrame>; SEAL_BATCH],
    ) -> Self {
        Self { place, frames }
    }

    fn pages(&self) -> impl Iterator<Item = (u64, u64)> {
        let base = self.place.base();
        self.frames
            .iter()
            .flatten()
            .zip((base..).step_by(PAGE_SIZE as usize))
            .map(|(frame, address)| (address, frame.address().get()))
    }
}

// Mapped in every address space until it drops. Running it borrows it, so none runs at the drop.
#[derive(Debug)]
pub struct Code(SealedCode);

impl Code {
    pub const fn entry(&self) -> u64 {
        self.0.place.base()
    }
}

impl AddressSpace {
    // A refusal drops the code; a table it linked stays for the next one.
    pub fn map_code(&mut self, code: SealedCode) -> Result<Code, MapError> {
        let base = code.place.base();
        if self.reach != Reach::Everywhere || !is_active() || self.root() != active_root() {
            return Err(MapError::NotYours(base));
        }
        self.table_for(TableRoot::Full, base, CODE_FLAGS, Level::Pt, None)?;
        for (address, physical) in code.pages() {
            if let Err(reason) = self.set(
                TableRoot::Full,
                address,
                physical,
                CODE_FLAGS,
                Level::Pt,
                None,
            ) {
                panic!("a free code place refused a page: {reason}");
            }
        }
        Ok(Code(code))
    }
}

impl Drop for Code {
    // Without the space's lock: the tables above stay for good, and only this value has the leaves.
    fn drop(&mut self) {
        let root = active_root();
        let mut flush = Flush::none();
        for (address, physical) in self.0.pages() {
            let slot = leaf_in(root, address)
                .unwrap_or_else(|reason| panic!("a code page went unmapped: {reason}"));
            assert!(
                slot.read().address() == physical,
                "a code page maps a frame its code does not own"
            );
            flush.merge(clear_mapping_slot(
                slot,
                address,
                Level::Pt,
                AddressSpaceRoots::shared(root),
            ));
        }
        flush.settle();
    }
}

pub(super) fn code_window_overlap(base: u64, len: u64) -> Option<u64> {
    ranges_overlap(
        CODE_WINDOW_START,
        CODE_WINDOW_END - CODE_WINDOW_START,
        base,
        len,
    )
    .then_some(base)
}

const _: () = {
    assert!(
        PLACE_BYTES.is_multiple_of(PAGE_SIZE) && Level::Pd.span().is_multiple_of(PLACE_BYTES),
        "one page table must cover a whole place"
    );
    assert!(
        CODE_WINDOW_START.is_multiple_of(Level::Pd.span()),
        "the code window must start at a page table's first page"
    );
};
