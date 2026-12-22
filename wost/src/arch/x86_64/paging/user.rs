use x86_paging::{
    ENTRIES, Entry, Flags, LARGE_PAGE_SIZE, Level, MappingRange, PAGE_SIZE, user_mapping_fits,
};

use super::walk::{Entries, EntrySlot, entry_slot, replace_mapping_slot, slot_in};
use super::{
    AddressSpace, Flush, MapError, NOT_THE_CALLERS, Reach, TableRoot, clear_mapping_slot, leaf_in,
    protected_stack_overlap,
};
use crate::mm::pool::{ArenaFrame, ArenaId, Earmark, FrameKind, Mappings, SealedFrame};
use crate::mm::{PhysicalAddress, Sealing};
use crate::sync::ThreadContext;

#[derive(Clone, Copy, Debug)]
pub enum FrameRef<'frame> {
    Writable(&'frame ArenaFrame),
    Sealing(&'frame Sealing<SealedFrame>),
    Sealed(&'frame SealedFrame),
}

impl<'frame> FrameRef<'frame> {
    const fn address(self) -> PhysicalAddress {
        match self {
            Self::Writable(frame) => frame.address(),
            Self::Sealing(frame) => frame.sealed().address(),
            Self::Sealed(frame) => frame.address(),
        }
    }

    const fn kind(self) -> FrameKind {
        match self {
            Self::Writable(frame) => frame.kind(),
            Self::Sealing(frame) => frame.sealed().kind(),
            Self::Sealed(frame) => frame.kind(),
        }
    }

    const fn mappings(self) -> &'frame Mappings {
        match self {
            Self::Writable(frame) => frame.mappings(),
            Self::Sealing(frame) => frame.sealed().mappings(),
            Self::Sealed(frame) => frame.mappings(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum UserAccess {
    Read,
    Write,
    Execute,
}

#[derive(Debug)]
pub struct FrameRun<'a> {
    space: &'a mut AddressSpace,
    tables: &'a mut Earmark,
    leaf_table: Option<(u64, Entries)>,
    access: UserAccess,
    next: u64,
    end: u64,
}

impl FrameRun<'_> {
    fn slot(&mut self, flags: Flags) -> Result<EntrySlot, MapError> {
        let region = self.next / LARGE_PAGE_SIZE;
        if let Some((mapped, table)) = &self.leaf_table
            && *mapped == region
        {
            return Ok(table.slot(Level::Pt.index(self.next)));
        }
        let (table, slot) = self.space.table_for(
            TableRoot::Full,
            self.next,
            flags,
            Level::Pt,
            Some(self.tables),
        )?;
        self.leaf_table = Some((region, Entries::at(table)?));
        Ok(slot)
    }

    pub fn map(&mut self, frame: FrameRef<'_>) -> Result<(), MapError> {
        let at = self.next;
        let flags = match (frame, self.access) {
            (_, UserAccess::Read) => Flags::USER.union(Flags::NO_EXECUTE),
            (FrameRef::Writable(_), UserAccess::Write) => {
                Flags::USER.union(Flags::NO_EXECUTE).union(Flags::WRITABLE)
            }
            (FrameRef::Sealed(_), UserAccess::Execute) => Flags::USER,
            _ => return Err(MapError::WriteExecute(at)),
        };
        if at >= self.end || frame.kind() != FrameKind::ArenaData {
            return Err(MapError::NotYours(at));
        }
        let physical = frame.address().get();
        MappingRange::new(at, physical, PAGE_SIZE)?;
        let flags = flags.difference(NOT_THE_CALLERS).union(Flags::PRESENT);
        if flags.is_write_execute() {
            return Err(MapError::WriteExecute(at));
        }
        let referenced = self
            .space
            .referenced_pages
            .checked_add(1)
            .ok_or(MapError::OutOfMemory)?;
        let writable = self.access == UserAccess::Write;
        if !frame.mappings().add(writable) {
            return Err(MapError::OutOfMemory);
        }
        // Count the translation before publishing the leaf.
        if let Err(reason) = self
            .slot(flags)
            .and_then(|slot| slot.install(at, physical, flags, Level::Pt))
        {
            frame.mappings().remove(writable);
            return Err(reason);
        }
        self.space.referenced_pages = referenced;
        self.next += PAGE_SIZE;
        Ok(())
    }
}

impl AddressSpace {
    pub fn map_frame(
        &mut self,
        at: u64,
        frame: FrameRef<'_>,
        access: UserAccess,
        tables: &mut Earmark,
    ) -> Result<(), MapError> {
        self.map_frames(at, 1, access, tables, |run| run.map(frame))
    }

    // The caller clears and flushes any installed prefix on failure.
    pub fn map_frames(
        &mut self,
        at: u64,
        pages: u64,
        access: UserAccess,
        tables: &mut Earmark,
        supply: impl FnOnce(&mut FrameRun<'_>) -> Result<(), MapError>,
    ) -> Result<(), MapError> {
        if self.reach != Reach::UserHalfOnly || pages == 0 {
            return Err(MapError::NotYours(at));
        }
        let len = pages.checked_mul(PAGE_SIZE).ok_or(MapError::NotYours(at))?;
        self.may_reach(at, len)?;
        if let Some(stack) = protected_stack_overlap(self.roots(), at, len) {
            return Err(MapError::Pinned(stack));
        }
        let mut run = FrameRun {
            space: self,
            tables,
            leaf_table: None,
            access,
            next: at,
            end: at + len,
        };
        supply(&mut run)?;
        if run.next != run.end {
            return Err(MapError::NotMapped(run.next));
        }
        Ok(())
    }

    // Clears only a leaf `map_frame` wrote for this frame; the caller waits for the flush, and the
    // frame's own token waits again before it is sealed or freed.
    pub fn clear_frame(&mut self, at: u64, frame: FrameRef<'_>) -> Result<Flush, MapError> {
        if !at.is_multiple_of(PAGE_SIZE) {
            return Err(MapError::Misaligned(at));
        }
        if self.reach != Reach::UserHalfOnly || !user_mapping_fits(at, PAGE_SIZE) {
            return Err(MapError::NotYours(at));
        }
        self.may_reach(at, PAGE_SIZE)?;
        if let Some(pinned) = protected_stack_overlap(self.roots(), at, PAGE_SIZE) {
            return Err(MapError::Pinned(pinned));
        }
        let slot = leaf_in(self.root(), at)?;
        let entry = slot.read();
        let flags = entry.flags();
        if !entry.is_present()
            || flags.contains(Flags::OWNED)
            || !flags.contains(Flags::USER)
            || entry.address() != frame.address().get()
        {
            return Err(MapError::NotMapped(at));
        }
        let remaining = self
            .referenced_pages
            .checked_sub(1)
            .ok_or(MapError::NotMapped(at))?;
        let flush = clear_mapping_slot(slot, at, Level::Pt, self.roots());
        frame.mappings().remove(flags.contains(Flags::WRITABLE));
        self.referenced_pages = remaining;
        Ok(flush)
    }

    pub fn replace_read_only(
        &mut self,
        at: u64,
        old: &SealedFrame,
        new: &ArenaFrame,
    ) -> Result<Flush, MapError> {
        self.replace_data_leaf(at, FrameRef::Sealed(old), FrameRef::Writable(new), false)
    }

    pub fn check_read_only(&self, at: u64, frame: FrameRef<'_>) -> Result<(), MapError> {
        self.read_only_leaf(at, frame).map(|_| ())
    }

    pub fn check_replace_read_only(
        &self,
        at: u64,
        old: &SealedFrame,
        new: &ArenaFrame,
    ) -> Result<(), MapError> {
        if new.kind() != FrameKind::ArenaData {
            return Err(MapError::NotYours(at));
        }
        self.read_only_leaf(at, FrameRef::Sealed(old))?;
        Entry::page(
            Level::Pt,
            new.address().get(),
            Flags::USER.union(Flags::NO_EXECUTE).union(Flags::PRESENT),
        )
        .map_err(|_| MapError::NotYours(at))?;
        Ok(())
    }

    pub fn promote_read_only(&mut self, at: u64, frame: &ArenaFrame) -> Result<Flush, MapError> {
        self.replace_data_leaf(
            at,
            FrameRef::Writable(frame),
            FrameRef::Writable(frame),
            true,
        )
    }

    #[expect(
        clippy::needless_pass_by_ref_mut,
        reason = "the exclusive borrow serializes page table edits"
    )]
    fn replace_data_leaf(
        &mut self,
        at: u64,
        old: FrameRef<'_>,
        new: FrameRef<'_>,
        writable: bool,
    ) -> Result<Flush, MapError> {
        if new.kind() != FrameKind::ArenaData {
            return Err(MapError::NotYours(at));
        }
        let slot = self.read_only_leaf(at, old)?;
        let mut flags = Flags::USER.union(Flags::NO_EXECUTE);
        if writable {
            flags = flags.union(Flags::WRITABLE);
        }
        let replacement = Entry::page(Level::Pt, new.address().get(), flags.union(Flags::PRESENT))
            .map_err(|_| MapError::NotYours(at))?;
        if !new.mappings().add(writable) {
            return Err(MapError::OutOfMemory);
        }
        let flush = replace_mapping_slot(slot, at, Level::Pt, self.roots(), replacement);
        old.mappings().remove(false);
        Ok(flush)
    }

    fn read_only_leaf(&self, at: u64, old: FrameRef<'_>) -> Result<EntrySlot, MapError> {
        if !at.is_multiple_of(PAGE_SIZE) {
            return Err(MapError::Misaligned(at));
        }
        if self.reach != Reach::UserHalfOnly || !user_mapping_fits(at, PAGE_SIZE) {
            return Err(MapError::NotYours(at));
        }
        self.may_reach(at, PAGE_SIZE)?;
        if protected_stack_overlap(self.roots(), at, PAGE_SIZE).is_some() {
            return Err(MapError::Pinned(at));
        }
        let slot = leaf_in(self.root(), at)?;
        let entry = slot.read();
        let flags = Flags::USER.union(Flags::NO_EXECUTE);
        if !entry.flags().contains(flags)
            || entry.flags().contains(Flags::OWNED)
            || entry.flags().contains(Flags::WRITABLE)
            || entry.address() != old.address().get()
        {
            return Err(MapError::NotMapped(at));
        }
        Ok(slot)
    }

    // Unlinks every table under the range that no entry uses any more, in one flush with `flush`,
    // so mapping and unmapping at fresh addresses never grows a space's tables.
    pub fn prune(&mut self, at: u64, len: u64, mut flush: Flush) -> Pruned {
        let mut pruned = Pruned {
            flush: Flush::none(),
            arena: self.arena,
            first: None,
        };
        if self.reach == Reach::UserHalfOnly
            && !self.is_reclaimed()
            && len != 0
            && user_mapping_fits(at, len)
        {
            for level in [Level::Pd, Level::Pdpt, Level::Pml4] {
                let span = level.span();
                let mut base = at & !(span - 1);
                while base < at + len {
                    self.unlink_if_empty(base, level, &mut flush, &mut pruned);
                    base += span;
                }
            }
        }
        pruned.flush = flush;
        pruned
    }

    fn unlink_if_empty(&mut self, base: u64, level: Level, flush: &mut Flush, pruned: &mut Pruned) {
        let Some(arena) = self.arena else {
            return;
        };
        let Ok(slot) = slot_in(self.root(), base, level) else {
            return;
        };
        let entry = slot.read();
        if !entry.is_present() || entry.is_huge() {
            return;
        }
        let table = PhysicalAddress::from_entry(entry);
        // A kernel-frame table from a self-test door is not this space's to return.
        if !ArenaFrame::is_linked(table, arena, FrameKind::Table) {
            return;
        }
        let Ok(entries) = Entries::at(table) else {
            return;
        };
        if (0..ENTRIES).any(|index| entries.slot(index).read().is_present()) {
            return;
        }
        let head = entries.slot(0);
        if level == Level::Pml4
            && let Ok(Some(paired)) = self.stripped_lower_slot(base)
        {
            paired.write(Entry::ABSENT);
        }
        flush.merge(clear_mapping_slot(slot, base, level, self.roots()));
        // A processor still caching the link reads a frame address there, which is never present.
        head.write(Entry::from_bits(
            pruned.first.map_or(0, PhysicalAddress::get),
        ));
        pruned.first = Some(table);
        self.arena_tables -= 1;
    }
}

// Tables unlinked from a space, each naming the next in its first entry, returned to their arena
// once every processor is past the flush.
#[must_use = "unlinked tables return only after their flush is waited for"]
#[derive(Debug)]
pub struct Pruned {
    flush: Flush,
    arena: Option<ArenaId>,
    first: Option<PhysicalAddress>,
}

impl Pruned {
    pub fn wait(mut self, context: &mut ThreadContext) {
        core::mem::replace(&mut self.flush, Flush::none()).wait(context);
    }
}

impl Drop for Pruned {
    fn drop(&mut self) {
        let Some(arena) = self.arena else {
            return;
        };
        // A processor past no flush may still walk them, so they stay charged until dissolve.
        let complete = self.flush.is_complete();
        while let Some(table) = self.first.take() {
            let Ok(head) = entry_slot(table, 0) else {
                panic!("an unlinked table lost its direct-map address");
            };
            self.first = PhysicalAddress::new(head.read().bits()).filter(|next| next.get() != 0);
            head.write(Entry::ABSENT);
            // SAFETY: `prune` unlinked this table of the arena from its one slot and put it on
            // this list only, so no other token for it exists.
            let frame = unsafe { ArenaFrame::from_link(table, arena, FrameKind::Table) };
            if complete {
                drop(frame);
            } else {
                frame.surrender();
            }
        }
    }
}
