use core::fmt;

use guest_cpu::nested::{ENTRIES, Entry, Level, PAGE_BYTES, State};
use native_abi::guest::MAX_RAM;

use super::PhysicalAddress;
use super::counted::Counted;
use super::direct::DirectSpan;
use super::dma::{DmaMappingOwner, TableWalks};
use super::pool::{self, ArenaFrame, ArenaId, ColourMask, Earmark, FrameKind, Refused};
use crate::arch::current::paging::AdmittedDeviceRange;
use crate::sync::ThreadContext;

const PAGE: usize = PAGE_BYTES as usize;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Fault {
    OutsideRam,
    NoMemory,
}

impl From<Refused> for Fault {
    fn from(_: Refused) -> Self {
        Self::NoMemory
    }
}

// What a processor may still hold of the entries before this change.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Change {
    // Only absent entries changed, which no processor caches.
    Filled,
    Replaced,
}

// A guest's memory, reached by the processor through nested tables whose entries alone name the
// frames below them. It changes only through `&mut self`, so never while the guest runs.
pub(crate) struct NestedSpace {
    root: ArenaFrame,
    bytes: u64,
    // Keeps every frame a shared entry names.
    origin: Option<FrozenSpace>,
    // The device domain that walks these tables. Until it retires, no frame below them is freed.
    lent: Option<DmaMappingOwner>,
}

impl NestedSpace {
    pub(crate) fn new(root: ArenaFrame, bytes: u64) -> Self {
        assert!(
            root.kind() == FrameKind::Table,
            "a nested root opened over a {:?} frame",
            root.kind()
        );
        Self {
            root,
            bytes,
            origin: None,
            lent: None,
        }
    }

    pub(crate) fn over(root: ArenaFrame, origin: &FrozenSpace) -> Self {
        let mut space = Self::new(root, origin.0.bytes);
        write_entry(&mut space.root, 0, origin.0.top);
        space.origin = Some(origin.clone());
        space
    }

    // A space with frames of its own for everything the image holds, `origin.frames()` of them.
    pub(crate) fn copy_of(root: ArenaFrame, origin: &FrozenSpace, earmark: &mut Earmark) -> Self {
        let mut space = Self::new(root, origin.0.bytes);
        if let State::Shared(table) = origin.0.top.state() {
            let copy = Copying::new(earmark, false).table(table, Level::Directory);
            write_entry(&mut space.root, 0, copy);
        }
        space
    }

    pub(crate) const fn bytes(&self) -> u64 {
        self.bytes
    }

    pub(crate) fn root(&self) -> u64 {
        self.root.address().get()
    }

    fn page_at(&self, at: u64) -> Option<u64> {
        let mut table = self.root();
        let mut level = Level::Root;
        loop {
            let address = match read_entry(table, level.index(at)).state() {
                State::Absent | State::Device => return None,
                State::Owned(address) | State::Shared(address) => address,
            };
            match level.below() {
                Some(below) => {
                    table = address;
                    level = below;
                }
                None => return Some(address),
            }
        }
    }

    // Gives the guest a page of its own at `at`: a zeroed one where it had none, or a copy of the
    // image's. A table on the way that the image owns is copied first, its entries still shared.
    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "tables change only while no processor or reader walks them"
    )]
    pub(crate) fn own(&mut self, context: &mut ThreadContext, at: u64) -> Result<Change, Fault> {
        if at >= self.bytes {
            return Err(Fault::OutsideRam);
        }
        let mut table = self.root();
        let mut level = Level::Root;
        let first = loop {
            match read_entry(table, level.index(at)).state() {
                State::Owned(address) => match level.below() {
                    Some(below) => {
                        table = address;
                        level = below;
                    }
                    None => return Ok(Change::Filled),
                },
                found => break found,
            }
        };
        let mut earmark = pool::earmark(context, self.root.arena(), level as u32 + 1)?;
        let change = if first == State::Absent {
            Change::Filled
        } else {
            Change::Replaced
        };
        loop {
            let index = level.index(at);
            let below = level.below();
            let mut frame = take(&mut earmark, below);
            if let State::Shared(source) = read_entry(table, index).state() {
                frame = copied(frame, source);
            }
            let address = frame.into_link().get();
            let entry = if below.is_some() {
                Entry::table(address)
            } else {
                Entry::page(address)
            };
            assert!(
                linked(table).write_u64(index * 8, entry.bits()),
                "a nested entry lies outside its table"
            );
            let Some(below) = below else {
                return Ok(change);
            };
            table = address;
            level = below;
        }
    }

    pub(crate) fn read(&self, at: u64, into: &mut [u8]) -> Result<(), Fault> {
        self.contains(at, into.len())?;
        let mut done = 0;
        while done < into.len() {
            let from = at + done as u64;
            let offset = (from % PAGE_BYTES) as usize;
            let end = into.len().min(done + PAGE - offset);
            let part = &mut into[done..end];
            match self.page_at(from) {
                Some(page) => assert!(
                    linked(page).read_at(offset, part),
                    "a guest read left its page"
                ),
                None => part.fill(0),
            }
            done = end;
        }
        Ok(())
    }

    pub(crate) fn write(
        &mut self,
        context: &mut ThreadContext,
        at: u64,
        from: &[u8],
    ) -> Result<Change, Fault> {
        self.contains(at, from.len())?;
        let mut change = Change::Filled;
        let mut page = at - at % PAGE_BYTES;
        while page < at + from.len() as u64 {
            if self.own(context, page)? == Change::Replaced {
                change = Change::Replaced;
            }
            page += PAGE_BYTES;
        }
        let mut done = 0;
        while done < from.len() {
            let into = at + done as u64;
            let offset = (into % PAGE_BYTES) as usize;
            let end = from.len().min(done + PAGE - offset);
            let written = self
                .page_at(into)
                .is_some_and(|page| linked(page).write_at(offset, &from[done..end]));
            assert!(written, "a guest write missed the page it just owned");
            done = end;
        }
        Ok(change)
    }

    // The table of the guest's own that holds the entry for `at` at `level`.
    fn table_at(&self, at: u64, level: Level) -> Option<u64> {
        let mut table = self.root();
        let mut found = Level::Root;
        while found != level {
            let State::Owned(address) = read_entry(table, found.index(at)).state() else {
                return None;
            };
            table = address;
            found = found.below()?;
        }
        Some(table)
    }

    // Lets a device walk the tables below the directory, which then stay as they are until
    // `reclaim`. Refuses unless the guest owns every page of its RAM.
    #[must_use = "a refused loan lets no device walk the tables"]
    pub(crate) fn lend(&mut self, owner: DmaMappingOwner, walks: TableWalks) -> bool {
        if self.origin.is_some() || self.lent.is_some() {
            return false;
        }
        let published = |table| walks == TableWalks::Coherent || linked(table).flush_all();
        let pages = (0..self.bytes)
            .step_by(Level::Table.span() as usize)
            .all(|at| {
                self.table_at(at, Level::Page).is_some_and(|table| {
                    let last = (self.bytes - at).min(Level::Table.span()) / PAGE_BYTES;
                    (0..last as usize)
                        .all(|index| matches!(read_entry(table, index).state(), State::Owned(_)))
                        && published(table)
                })
            });
        let ready = pages && self.gigabytes().all(|(_, table)| published(table));
        if ready {
            self.lent = Some(owner);
        }
        ready
    }

    // Where each gigabyte of RAM starts, and the table that maps it.
    pub(crate) fn gigabytes(&self) -> impl Iterator<Item = (u64, u64)> + '_ {
        (0..self.bytes)
            .step_by(Level::Directory.span() as usize)
            .filter_map(|at| Some((at, self.table_at(at, Level::Table)?)))
    }

    pub(crate) fn is_lent_to(&self, owner: DmaMappingOwner) -> bool {
        self.lent == Some(owner)
    }

    pub(crate) const fn is_lent(&self) -> bool {
        self.lent.is_some()
    }

    // The caller drained the domain that walked the tables.
    pub(crate) fn reclaim(&mut self, owner: DmaMappingOwner) {
        assert!(
            self.is_lent_to(owner),
            "a guest's memory came back from a domain that never had it"
        );
        self.lent = None;
    }

    // Maps the pages of `range` that `shown` admits from `at`, in a gigabyte that holds no RAM.
    pub(crate) fn map_device(
        &mut self,
        context: &mut ThreadContext,
        at: u64,
        range: &AdmittedDeviceRange,
        shown: impl Fn(u64) -> bool,
    ) -> Result<(), Fault> {
        let bytes = range.page_end() - range.page_start();
        let end = at.checked_add(bytes).ok_or(Fault::OutsideRam)?;
        if !at.is_multiple_of(PAGE_BYTES)
            || at < self.bytes.next_multiple_of(Level::Directory.span())
            || end > MAX_RAM
        {
            return Err(Fault::OutsideRam);
        }
        for offset in (0..bytes).step_by(PAGE).filter(|offset| shown(*offset)) {
            let page = at + offset;
            let table = self.table_for(context, page)?;
            let entry = Entry::device(range.page_start() + offset);
            assert!(
                linked(table).write_u64(Level::Page.index(page) * 8, entry.bits()),
                "a nested entry lies outside its table"
            );
        }
        Ok(())
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "tables change only while no processor or reader walks them"
    )]
    fn table_for(&mut self, context: &mut ThreadContext, at: u64) -> Result<u64, Fault> {
        let mut table = self.root();
        let mut level = Level::Root;
        while let Some(below) = level.below() {
            let index = level.index(at);
            table = match read_entry(table, index).state() {
                State::Owned(address) => address,
                State::Absent => {
                    let mut earmark = pool::earmark(context, self.root.arena(), 1)?;
                    let made = take(&mut earmark, Some(below)).into_link().get();
                    assert!(
                        linked(table).write_u64(index * 8, Entry::table(made).bits()),
                        "a nested entry lies outside its table"
                    );
                    made
                }
                State::Shared(_) | State::Device => return Err(Fault::OutsideRam),
            };
            level = below;
        }
        Ok(table)
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "tables change only while no processor or reader walks them"
    )]
    pub(crate) fn unmap_devices(&mut self, from: u64, bytes: u64) {
        for at in (from..from + bytes).step_by(Level::Table.span() as usize) {
            let Some(table) = self.table_at(at, Level::Page) else {
                continue;
            };
            for index in 0..ENTRIES {
                if read_entry(table, index).state() == State::Device {
                    assert!(
                        linked(table).write_u64(index * 8, Entry::ABSENT.bits()),
                        "a nested entry lies outside its table"
                    );
                }
            }
        }
    }

    fn contains(&self, at: u64, bytes: usize) -> Result<(), Fault> {
        at.checked_add(bytes as u64)
            .filter(|end| *end <= self.bytes)
            .map(|_| ())
            .ok_or(Fault::OutsideRam)
    }

    // Copies every page the guest has into `arena`, whose frames outlive the guest's.
    pub(crate) fn freeze(
        &self,
        context: &mut ThreadContext,
        arena: ArenaId,
    ) -> Result<FrozenSpace, Fault> {
        let below = match read_entry(self.root(), 0).state() {
            State::Absent | State::Device => None,
            State::Owned(address) | State::Shared(address) => Some(address),
        };
        let frames = below.map_or(0, |table| count(table, Level::Directory));
        let frames = u32::try_from(frames).map_err(|_| Fault::NoMemory)?;
        let mut earmark = pool::earmark(context, arena, frames + 1)?;
        let home = earmark
            .take(FrameKind::ArenaObject)
            .ok_or(Fault::NoMemory)?;
        let mut copying = Copying::new(&mut earmark, true);
        let top = below.map_or(Entry::ABSENT, |table| {
            copying.table(table, Level::Directory)
        });
        let colours = copying.colours;
        Ok(FrozenSpace(Counted::new(
            Frozen {
                top,
                bytes: self.bytes,
                frames,
                colours,
                arena,
            },
            home,
        )))
    }
}

impl fmt::Debug for NestedSpace {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NestedSpace")
            .field("root", &self.root)
            .field("bytes", &self.bytes)
            .finish_non_exhaustive()
    }
}

impl Drop for NestedSpace {
    fn drop(&mut self) {
        let top = read_entry(self.root(), 0);
        if let State::Owned(table) = top.state() {
            let end = if self.is_lent() {
                Ending::Quarantined
            } else {
                Ending::Owned
            };
            release(table, Some(Level::Directory), self.root.arena(), end);
        }
    }
}

// Pages and tables no one writes again, in the form a guest's own tables link them.
#[derive(Clone)]
pub(crate) struct FrozenSpace(Counted<Frozen>);

impl FrozenSpace {
    pub(crate) fn bytes(&self) -> u64 {
        self.0.bytes
    }

    pub(crate) fn frames(&self) -> u32 {
        self.0.frames
    }

    pub(crate) fn is_within(&self, mask: ColourMask) -> bool {
        self.0.colours == 0
            || pool::colour_mask(self.0.colours).is_some_and(|colours| colours.is_within(mask))
    }
}

struct Frozen {
    top: Entry,
    bytes: u64,
    // The tables and pages below `top`, and a bit for each cache colour they use.
    frames: u32,
    colours: u64,
    arena: ArenaId,
}

impl Drop for Frozen {
    fn drop(&mut self) {
        if let State::Shared(table) = self.top.state() {
            release(table, Some(Level::Directory), self.arena, Ending::Frozen);
        }
    }
}

fn take(earmark: &mut Earmark, below: Option<Level>) -> ArenaFrame {
    earmark
        .take(kind_at(below))
        .unwrap_or_else(|| panic!("a counted earmark ran out of frames"))
}

// What an entry names: a table while a level lies below it, else a page.
const fn kind_at(below: Option<Level>) -> FrameKind {
    if below.is_some() {
        FrameKind::Table
    } else {
        FrameKind::ArenaData
    }
}

// The frame an entry of this module names. Entries are written only here, each with a frame
// `into_link` left charged, and a frame is rebuilt only when the space or image it lies in drops.
fn linked<'space>(address: u64) -> DirectSpan<'space> {
    let span = PhysicalAddress::new(address).and_then(|address| {
        // SAFETY: the frame stays charged and writable in the direct map while the space or image
        // whose entry named it is borrowed by the caller, and its bytes back no Rust value.
        unsafe { DirectSpan::from_proven_run(address, PAGE_BYTES) }
    });
    span.unwrap_or_else(|| panic!("a nested frame lost its direct-map address"))
}

fn read_entry(table: u64, index: usize) -> Entry {
    let bits = linked(table)
        .read_u64(index * 8)
        .unwrap_or_else(|| panic!("a nested entry lies outside its table"));
    Entry::from_bits(bits)
}

fn write_entry(table: &mut ArenaFrame, index: usize, entry: Entry) {
    assert!(
        table.write_at(index * 8, &entry.bits().to_le_bytes()),
        "a nested entry lies outside its table"
    );
}

fn copied(into: ArenaFrame, source: u64) -> ArenaFrame {
    assert!(
        into.span().copy_words_from(&linked(source), 0..PAGE),
        "a nested page copy left its page"
    );
    into
}

fn count(table: u64, level: Level) -> u64 {
    let below = level.below();
    (0..ENTRIES)
        .map(|index| match (read_entry(table, index).state(), below) {
            (State::Absent | State::Device, _) => 0,
            (State::Owned(address) | State::Shared(address), Some(below)) => count(address, below),
            (_, None) => 1,
        })
        .sum::<u64>()
        + 1
}

// A copy of tables and pages into earmarked frames, linked as an image's or as a guest's own.
struct Copying<'earmark> {
    earmark: &'earmark mut Earmark,
    shared: bool,
    colours: u64,
}

impl<'earmark> Copying<'earmark> {
    const fn new(earmark: &'earmark mut Earmark, shared: bool) -> Self {
        Self {
            earmark,
            shared,
            colours: 0,
        }
    }

    fn table(&mut self, table: u64, level: Level) -> Entry {
        let mut copy = take(self.earmark, Some(level));
        for index in 0..ENTRIES {
            let address = match read_entry(table, index).state() {
                State::Absent | State::Device => continue,
                State::Owned(address) | State::Shared(address) => address,
            };
            let entry = if let Some(below) = level.below() {
                self.table(address, below)
            } else {
                let page = copied(take(self.earmark, None), address);
                self.link(page, Entry::page)
            };
            write_entry(&mut copy, index, entry);
        }
        self.link(copy, Entry::table)
    }

    fn link(&mut self, frame: ArenaFrame, form: impl FnOnce(u64) -> Entry) -> Entry {
        let address = frame.into_link().get();
        self.colours |= 1 << (address / PAGE_BYTES % u64::from(pool::colours()));
        let entry = form(address);
        if self.shared { entry.shared() } else { entry }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Ending {
    Owned,
    Frozen,
    // A device may still reach the frames, so none is used again.
    Quarantined,
}

// Ends what `address` names and everything below it that the same owner holds: an image's
// entries are all shared, and a guest owns nothing below a shared entry.
fn release(address: u64, level: Option<Level>, arena: ArenaId, ending: Ending) {
    let Some(link) = PhysicalAddress::new(address) else {
        panic!("a nested entry names no physical frame");
    };
    // SAFETY: the caller drops the only space or image whose entry names this frame, and visits
    // each entry once, so no other token for it exists.
    let frame = unsafe { ArenaFrame::from_link(link, arena, kind_at(level)) };
    if let Some(level) = level {
        for index in 0..ENTRIES {
            match read_entry(address, index).state() {
                State::Owned(below) if ending != Ending::Frozen => {
                    release(below, level.below(), arena, ending);
                }
                State::Shared(below) if ending == Ending::Frozen => {
                    release(below, level.below(), arena, ending);
                }
                _ => {}
            }
        }
    }
    if ending == Ending::Quarantined {
        frame.quarantine();
    } else {
        drop(frame);
    }
}
