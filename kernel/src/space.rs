use memory_object::{
    Backed, Extent, ObjectState, PLACEMENT_SAMPLES, Record, RecordRefusal, Records, place,
};
use native_abi::limits::{PLACEMENT_START, USER_MAPPING_END};
use world_tree::NodeRef;
use wost::arch::current::paging::{AddressSpace, Flush, FrameRef, MapError, UserAccess};
use wost::mm::SharedFrame;
use wost::mm::pool::Earmark;
use wost::mm::slab::Blank;
use x86_paging::{PAGE_SIZE, UserTableFootprint, user_mapping_fits};

use crate::arena::{Local, Pages};
use crate::memory::{self, Claim, CowPromotion, Foreign, MemoryObject, Source};
use crate::thread::ThreadContext;
use crate::world::{MemoryPool, World};

mod image;
mod private;
pub(crate) mod staged;

pub(crate) use image::{HELD, Image};
use private::PrivatePage;
pub(crate) use staged::{Absent, Staged};

#[derive(Clone, Copy)]
pub(crate) enum CowStep {
    CheckSource,
    Replace,
    CheckOwned,
    Promote,
}

const _: () = assert!(
    native_abi::limits::SPACE_RECORDS as usize == memory_object::RECORDS,
    "the ABI's record limit is the record set's"
);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Target {
    // The record holds a strong reference to the object, and a writer while it maps `Write`.
    Object {
        memory: Local<MemoryObject>,
        first: u32,
    },
    Template(Local<MemoryObject>),
    Private(u8),
    // A strong reference to the ancestor's sealed object, released only after shootdown.
    Snapshot {
        object: Foreign,
        first: u32,
    },
    // Weak: another world's object through the slot its owner prepaid, and a writer while it maps
    // `Write`. The owner takes the record down before the object's frames go.
    Foreign {
        object: Foreign,
        first: u32,
        claim: Claim,
    },
    // A ring, buffer 0 or time page, whose frame the space keeps while it maps it.
    Shared(Page),
    Guard,
    // Room an executable map is carved from, mapped to nothing.
    Reserved,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Page {
    Ring,
    Data,
    Time,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Mapping {
    pub(crate) access: UserAccess,
    pub(crate) target: Target,
}

impl Backed for Mapping {
    fn object(&self) -> Option<u64> {
        match self.target {
            Target::Object { memory, .. } => Some(memory.to_bits()),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum MapRefusal {
    Taken,
    Full,
    Frames(MapError),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum UnmapRefusal {
    NotFound,
    NotAnObject,
}

#[derive(Debug)]
struct Mappings(Records<Mapping>);

impl Blank for Mappings {
    const BLANK: Self = Self(Records::EMPTY);
}

#[derive(Debug)]
struct PrivatePages([Option<PrivatePage>; memory_object::RECORDS]);

impl Blank for PrivatePages {
    const BLANK: Self = Self([const { None }; memory_object::RECORDS]);
}

// A user address space and the records every present user leaf in it is the image of.
#[derive(Debug)]
pub(crate) struct Space {
    address: AddressSpace,
    seed: [u8; 32],
    counter: u64,
    records: Pages<Mappings>,
    shared: [Option<SharedFrame>; 3],
    private: Pages<PrivatePages>,
}

impl Space {
    pub(crate) fn frames_for() -> u32 {
        Pages::<Mappings>::frames_for(1) + Pages::<PrivatePages>::frames_for(1)
    }

    // The records live in the world's arena, so the space itself stays small to move.
    pub(crate) fn new(address: AddressSpace, seed: [u8; 32], earmark: &mut Earmark) -> Self {
        Self {
            address,
            seed,
            counter: 0,
            records: Pages::build(earmark, 1),
            shared: [const { None }; 3],
            private: Pages::build(earmark, 1),
        }
    }

    fn records(&mut self) -> &mut Records<Mapping> {
        let Some(Mappings(records)) = self.records.get_mut(0) else {
            panic!("a space lost its record page");
        };
        records
    }

    fn private(&self, slot: u8) -> Option<&PrivatePage> {
        self.private.get(0)?.0.get(usize::from(slot))?.as_ref()
    }

    fn put_private(&mut self, page: PrivatePage) -> Option<u8> {
        let slots = &mut self.private.get_mut(0)?.0;
        let index = slots.iter().position(Option::is_none)?;
        let slot = u8::try_from(index).ok()?;
        slots[index] = Some(page);
        Some(slot)
    }

    fn take_private(&mut self, slot: u8) -> Option<PrivatePage> {
        self.private
            .get_mut(0)?
            .0
            .get_mut(usize::from(slot))?
            .take()
    }

    pub(crate) fn address(&mut self) -> &mut AddressSpace {
        &mut self.address
    }

    pub(crate) fn stage_private(
        &mut self,
        at: u64,
        memory: Local<MemoryObject>,
    ) -> Result<(), MapRefusal> {
        if !user_mapping_fits(at, PAGE_SIZE) || self.template().is_some() {
            return Err(MapRefusal::Taken);
        }
        let extent = Extent::new(at / PAGE_SIZE, 1).ok_or(MapRefusal::Taken)?;
        self.records()
            .insert(
                extent,
                Mapping {
                    access: UserAccess::Write,
                    target: Target::Template(memory),
                },
            )
            .map_err(|reason| match reason {
                RecordRefusal::Full => MapRefusal::Full,
                _ => MapRefusal::Taken,
            })
    }

    fn template(&mut self) -> Option<(usize, Local<MemoryObject>)> {
        let records = self.records();
        (0..records.count()).find_map(|at| match records.get(at)?.value.target {
            Target::Template(memory) => Some((at, memory)),
            _ => None,
        })
    }

    pub(crate) fn has_template(&mut self) -> bool {
        self.template().is_some()
    }

    pub(crate) fn write_private(&mut self, context: &mut ThreadContext, at: u64) -> bool {
        let Some((slot, first)) = Extent::new(at / PAGE_SIZE, 1)
            .and_then(|page| self.records().covering(page))
            .and_then(|record| match record.value.target {
                Target::Private(slot) => Some((slot, record.extent.first())),
                _ => None,
            })
        else {
            return false;
        };
        self.private
            .get_mut(0)
            .and_then(|pages| pages.0.get_mut(usize::from(slot)))
            .and_then(Option::as_mut)
            .unwrap_or_else(|| panic!("a private mapping lost its page"))
            .write(context, &mut self.address, first * PAGE_SIZE);
        true
    }

    pub(crate) fn writable_object_at(&mut self, at: u64) -> Option<Local<MemoryObject>> {
        let record =
            Extent::new(at / PAGE_SIZE, 1).and_then(|page| self.records().covering(page))?;
        if record.value.access != UserAccess::Write {
            return None;
        }
        match record.value.target {
            Target::Object { memory, .. } => Some(memory),
            _ => None,
        }
    }

    pub(crate) fn writable_leaf_at(&self, at: u64) -> bool {
        self.address
            .lookup(at)
            .is_some_and(|(_, flags)| flags.contains(x86_paging::Flags::WRITABLE))
    }

    pub(crate) fn cow_aliases(
        &mut self,
        memory: Local<MemoryObject>,
        promotion: &CowPromotion<'_>,
        step: CowStep,
        flush: &mut Flush,
    ) -> Result<(), MapError> {
        let count = self.records().count();
        for index in 0..count {
            let Some(record) = self.records().get(index) else {
                panic!("a recorded object alias vanished during promotion");
            };
            let Target::Object {
                memory: named,
                first,
            } = record.value.target
            else {
                continue;
            };
            if named != memory {
                continue;
            }
            for offset in 0..record.extent.pages() {
                let page = first
                    .checked_add(u32::try_from(offset).map_err(|_| MapError::OutOfMemory)?)
                    .ok_or(MapError::OutOfMemory)?;
                let at = (record.extent.first() + offset) * PAGE_SIZE;
                promotion.with_frames(page, |old, new| {
                    let changed = match step {
                        CowStep::CheckSource => {
                            self.address.check_replace_read_only(at, old, new)?;
                            Flush::none()
                        }
                        CowStep::Replace => self.address.replace_read_only(at, old, new)?,
                        CowStep::CheckOwned => {
                            self.address.check_read_only(at, FrameRef::Writable(new))?;
                            Flush::none()
                        }
                        CowStep::Promote => {
                            if record.value.access == UserAccess::Write {
                                self.address.promote_read_only(at, new)?
                            } else {
                                Flush::none()
                            }
                        }
                    };
                    flush.merge(changed);
                    Ok::<(), MapError>(())
                })?;
            }
        }
        Ok(())
    }

    // A seeded address for `pages` pages recorded as `mapping`, above `guard` pages left unmapped.
    // It takes over the references the mapping carries and lets them go on a refusal.
    pub(crate) fn place(
        &mut self,
        world: &World,
        pages: u64,
        guard: u64,
        mapping: Mapping,
    ) -> Option<u64> {
        let placed = self.record_placed(pages, guard, 0, mapping);
        if placed.is_none() {
            release(world, mapping);
        }
        placed
    }

    // A seeded range of `pages` pages aligned to `2^align` pages, recorded as reserved.
    pub(crate) fn reserve(&mut self, pages: u64, align: u8) -> Option<u64> {
        let mapping = Mapping {
            access: UserAccess::Read,
            target: Target::Reserved,
        };
        self.record_placed(pages, 0, align, mapping)
    }

    // A reservation at a fixed address, for an image linked there; `false` when the range is taken.
    pub(crate) fn reserve_at(&mut self, at: u64, pages: u64) -> bool {
        if !pages
            .checked_mul(PAGE_SIZE)
            .is_some_and(|length| user_mapping_fits(at, length))
        {
            return false;
        }
        let mapping = Mapping {
            access: UserAccess::Read,
            target: Target::Reserved,
        };
        Extent::new(at / PAGE_SIZE, pages)
            .filter(|_| at.is_multiple_of(PAGE_SIZE))
            .is_some_and(|extent| self.records().insert(extent, mapping).is_ok())
    }

    fn record_placed(
        &mut self,
        pages: u64,
        guard: u64,
        align: u8,
        mapping: Mapping,
    ) -> Option<u64> {
        let range = Extent::new(
            PLACEMENT_START / PAGE_SIZE,
            (USER_MAPPING_END - PLACEMENT_START) / PAGE_SIZE,
        )?;
        let total = pages.checked_add(guard)?;
        let mut samples = [0u64; PLACEMENT_SAMPLES as usize];
        for (index, sample) in (0u64..).zip(samples.iter_mut()) {
            let index = self.counter.wrapping_add(index);
            let [a, b, c, d, e, f, g, h, ..] =
                entropy::derive(&self.seed, b"placement", index, wost::mm::wipe);
            *sample = u64::from_le_bytes([a, b, c, d, e, f, g, h]);
        }
        let counter = self.counter;
        let placed = place(self.records(), &samples, counter, range, total, align).ok()?;
        let extent = Extent::new(placed.first + guard, pages)?;
        // Both records fit or neither is made, so a refusal leaves the set as it was.
        if self.records().count() + usize::from(guard != 0) + 1 > memory_object::RECORDS {
            return None;
        }
        if guard != 0 {
            let fence = Mapping {
                access: UserAccess::Read,
                target: Target::Guard,
            };
            self.records()
                .insert(Extent::new(placed.first, guard)?, fence)
                .ok()?;
        }
        self.records().insert(extent, mapping).ok()?;
        self.counter = placed.counter;
        Some(extent.first() * PAGE_SIZE)
    }

    // Records the mapping at `at` and maps its pages of `object`, its tables taken from `tables`.
    // A refusal leaves no record and no leaf, and the references the mapping names stay the
    // caller's.
    pub(crate) fn map(
        &mut self,
        context: &mut ThreadContext,
        object: &MemoryObject,
        tables: &mut Earmark,
        at: u64,
        pages: u64,
        mapping: Mapping,
    ) -> Result<(), MapRefusal> {
        let first = match mapping.target {
            Target::Object { first, .. } | Target::Foreign { first, .. } => first,
            Target::Template(_)
            | Target::Private(_)
            | Target::Snapshot { .. }
            | Target::Shared(_)
            | Target::Guard
            | Target::Reserved => {
                panic!("a space mapped a record of no object")
            }
        };
        let extent = Extent::new(at / PAGE_SIZE, pages).ok_or(MapRefusal::Taken)?;
        let refused = |refusal| match refusal {
            RecordRefusal::Full => MapRefusal::Full,
            _ => MapRefusal::Taken,
        };
        // An executable map lands only inside a reservation, whose remainders stay reserved.
        let carved = if mapping.access == UserAccess::Execute {
            let reservation = self
                .records()
                .covering(extent)
                .filter(|record| record.value.target == Target::Reserved)
                .ok_or(MapRefusal::Taken)?;
            self.records().carve(extent, mapping).map_err(refused)?;
            Some(reservation)
        } else {
            self.records().insert(extent, mapping).map_err(refused)?;
            None
        };
        let filled = self.fill_from(context, object, tables, extent, mapping.access, first);
        filled.map_err(|reason| {
            let removed = self.records().remove(extent);
            assert!(removed.is_ok(), "a refused mapping lost its record");
            if let Some(reservation) = carved {
                self.restore(reservation, extent);
            }
            MapRefusal::Frames(reason)
        })
    }

    // The reservation an executable record was carved from, whole again.
    fn restore(&mut self, reservation: Record<Mapping>, carved: Extent) {
        let whole = reservation.extent;
        let left = Extent::new(whole.first(), carved.first() - whole.first());
        let right = Extent::new(carved.end(), whole.end() - carved.end());
        for remainder in [left, right].into_iter().flatten() {
            let removed = self.records().remove(remainder);
            assert!(removed.is_ok(), "a carved reservation lost a remainder");
        }
        let inserted = self.records().insert(whole, reservation.value);
        assert!(inserted.is_ok(), "a reservation could not be made whole");
    }

    // Maps every page of the object record at `at`; a refusal clears what it mapped.
    pub(crate) fn fill(
        &mut self,
        context: &mut ThreadContext,
        world: &World,
        tables: &mut Earmark,
        at: u64,
    ) -> Result<(), MapError> {
        let Some((extent, access, memory, first)) = self.object_record(at) else {
            panic!("a space filled a record that names no object");
        };
        let Some(object) = world.memories.hold(memory) else {
            panic!("a mapping record outlived the object it holds");
        };
        self.fill_from(context, &object, tables, extent, access, first)
    }

    fn fill_from(
        &mut self,
        context: &mut ThreadContext,
        object: &MemoryObject,
        tables: &mut Earmark,
        extent: Extent,
        access: UserAccess,
        first: u32,
    ) -> Result<(), MapError> {
        let at = extent.first() * PAGE_SIZE;
        let mut installed = 0;
        let filled = self.address.map_frames(
            at,
            extent.pages(),
            object.mapping_access(access),
            tables,
            |run| {
                object.frames(context, first, extent.pages(), |page, frame| {
                    run.map(frame)?;
                    installed = page + 1;
                    Ok(())
                })
            },
        );
        if filled.is_err() {
            let flush = Extent::new(extent.first(), installed).map_or_else(Flush::none, |prefix| {
                self.clear_object(context, object, prefix, first)
            });
            self.address
                .prune(at, extent.pages() * PAGE_SIZE, flush)
                .wait(context);
        }
        filled
    }

    // Maps the one page of the shared record at `at`, its table taken from `tables`; the space keeps
    // the frame until it clears.
    pub(crate) fn share(
        &mut self,
        tables: &mut Earmark,
        at: u64,
        frame: SharedFrame,
    ) -> Result<(), MapError> {
        let record = Extent::new(at / PAGE_SIZE, 1)
            .and_then(|extent| self.records().covering(extent))
            .filter(|record| record.extent.first() * PAGE_SIZE == at && record.extent.pages() == 1);
        let Some(Record {
            value:
                Mapping {
                    access,
                    target: Target::Shared(page),
                },
            ..
        }) = record
        else {
            panic!("a space shared a page at {at:#x} with no shared record there");
        };
        let slot = &mut self.shared[page as usize];
        assert!(slot.is_none(), "a shared record was mapped twice");
        let frame = slot.insert(frame);
        self.address.map_frame(at, frame.frame(), access, tables)
    }

    // Whole object records only; the record's references go after the flush completes.
    pub(crate) fn unmap(
        &mut self,
        context: &mut ThreadContext,
        world: &World,
        at: u64,
        pages: u64,
    ) -> Result<(), UnmapRefusal> {
        let extent = Extent::new(at / PAGE_SIZE, pages).ok_or(UnmapRefusal::NotFound)?;
        let mapping = self
            .records()
            .covering(extent)
            .filter(|record| record.extent == extent)
            .ok_or(UnmapRefusal::NotFound)?
            .value;
        if !matches!(
            mapping.target,
            Target::Object { .. }
                | Target::Foreign { .. }
                | Target::Snapshot { .. }
                | Target::Private(_)
                | Target::Template(_)
        ) {
            return Err(UnmapRefusal::NotAnObject);
        }
        let removed = self.records().remove(extent);
        assert!(removed.is_ok(), "an unmapped record vanished");
        let flush = self.clear_record(context, world, extent, mapping);
        self.address
            .prune(at, pages * PAGE_SIZE, flush)
            .wait(context);
        if let Target::Private(slot) = mapping.target {
            let _ = self.take_private(slot);
        }
        release(world, mapping);
        Ok(())
    }

    // Every object record is cleared, then released once the flush completes; the space is then
    // ready to be reclaimed.
    pub(crate) fn clear(&mut self, context: &mut ThreadContext, world: &World) {
        let mut flush = Flush::none();
        for position in 0..self.records().count() {
            if let Some(record) = self.records().get(position) {
                flush.merge(self.clear_record(context, world, record.extent, record.value));
            }
        }
        flush.wait(context);
        self.shared = [const { None }; 3];
        self.private
            .get_mut(0)
            .unwrap_or_else(|| panic!("a space lost its private page collection"))
            .0
            .fill_with(|| None);
        while let Some(record) = self.records().get(0) {
            let removed = self.records().remove(record.extent);
            assert!(removed.is_ok(), "a cleared record vanished");
            release(world, record.value);
        }
    }

    // A page never mapped (a spawn refused part way) has no leaf to clear.
    fn clear_record(
        &mut self,
        context: &mut ThreadContext,
        world: &World,
        extent: Extent,
        mapping: Mapping,
    ) -> Flush {
        let at = extent.first() * PAGE_SIZE;
        match mapping.target {
            Target::Object { memory, first } => {
                let Some(object) = world.memories.hold(memory) else {
                    panic!("a mapping record outlived the object it holds");
                };
                self.clear_object(context, &object, extent, first)
            }
            Target::Foreign { object, first, .. } | Target::Snapshot { object, first } => {
                let Some(object) = object.reach() else {
                    panic!("a foreign mapping outlived the object it maps");
                };
                self.clear_object(context, &object, extent, first)
            }
            Target::Private(slot) => self
                .private
                .get(0)
                .and_then(|pages| pages.0.get(usize::from(slot)))
                .and_then(Option::as_ref)
                .unwrap_or_else(|| panic!("a private mapping lost its page"))
                .clear(context, &mut self.address, at),
            Target::Shared(page) => {
                let Some(frame) = &self.shared[page as usize] else {
                    return Flush::none();
                };
                match self.address.clear_frame(at, frame.frame()) {
                    Ok(flush) => flush,
                    Err(MapError::NotMapped(_)) => Flush::none(),
                    Err(reason) => panic!("a shared page refused to clear: {reason}"),
                }
            }
            Target::Template(_) | Target::Guard | Target::Reserved => Flush::none(),
        }
    }

    // A page never mapped (a fill refused part way) has no leaf to clear.
    fn clear_object(
        &mut self,
        context: &mut ThreadContext,
        object: &MemoryObject,
        extent: Extent,
        first: u32,
    ) -> Flush {
        let at = extent.first() * PAGE_SIZE;
        let mut flush = Flush::none();
        let cleared = object.frames(context, first, extent.pages(), |page, frame| {
            match self.address.clear_frame(at + page * PAGE_SIZE, frame) {
                Ok(cleared) => flush.merge(cleared),
                Err(MapError::NotMapped(_)) => {}
                Err(reason) => return Err(reason),
            }
            Ok(())
        });
        if let Err(reason) = cleared {
            panic!("a recorded mapping refused to clear: {reason}");
        }
        flush
    }

    // The record at `at` that maps `object` through `claim`, taken down and flushed, with its access;
    // `None` when the mapper took it down first.
    pub(crate) fn withdraw(
        &mut self,
        context: &mut ThreadContext,
        object: &MemoryObject,
        mapped: Foreign,
        claim: Claim,
        at: u64,
    ) -> Option<UserAccess> {
        let record = self.records().covering(Extent::new(at / PAGE_SIZE, 1)?)?;
        let Target::Foreign {
            object: named,
            first,
            claim: held,
        } = record.value.target
        else {
            return None;
        };
        if named != mapped || held != claim || record.extent.first() * PAGE_SIZE != at {
            return None;
        }
        let removed = self.records().remove(record.extent);
        assert!(removed.is_ok(), "a withdrawn record vanished");
        let flush = self.clear_object(context, object, record.extent, first);
        self.address
            .prune(at, record.extent.pages() * PAGE_SIZE, flush)
            .wait(context);
        Some(record.value.access)
    }

    // Every record whose slot its owner is revoking comes down, flushed, and the slot goes back.
    pub(crate) fn withdraw_revoked(&mut self, context: &mut ThreadContext) {
        let mut position = 0;
        while let Some(record) = self.records().get(position) {
            let Target::Foreign {
                object: mapped,
                claim,
                ..
            } = record.value.target
            else {
                position += 1;
                continue;
            };
            let Some(object) = mapped.reach().filter(|object| object.revoking(claim)) else {
                position += 1;
                continue;
            };
            let at = record.extent.first() * PAGE_SIZE;
            if self.withdraw(context, &object, mapped, claim, at) == Some(UserAccess::Write) {
                object.release_writer();
            }
            object.finish(claim);
        }
    }

    // A thread starts only inside an executable record of a sealed executable object, on a
    // 16-byte aligned stack top whose first push lands in a writable object record.
    pub(crate) fn admits_thread(&mut self, world: &World, entry: u64, stack: u64) -> bool {
        self.admits_start(world, entry, stack, 8)
    }

    // As `admits_thread`, with the `below` bytes under the stack top in one writable record.
    pub(crate) fn admits_start(
        &mut self,
        world: &World,
        entry: u64,
        stack: u64,
        below: u64,
    ) -> bool {
        let executable = Extent::new(entry / PAGE_SIZE, 1)
            .and_then(|page| self.records().covering(page))
            .filter(|record| record.value.access == UserAccess::Execute)
            .is_some_and(|record| match record.value.target {
                Target::Object { memory, .. } => world
                    .memories
                    .hold(memory)
                    .is_some_and(|object| object.state() == ObjectState::SealedExec),
                _ => false,
            });
        let lowest = stack
            .checked_sub(below)
            .and_then(|lowest| self.object_record(lowest));
        let highest = stack
            .checked_sub(1)
            .and_then(|highest| self.object_record(highest));
        let writable = stack.is_multiple_of(16)
            && below != 0
            && lowest.is_some_and(|(extent, access, ..)| {
                access == UserAccess::Write && highest.is_some_and(|(other, ..)| other == extent)
            });
        executable && writable
    }

    // Room for `more` records, and no record a copy or a process could not carry.
    pub(crate) fn is_stageable(&mut self, more: usize) -> bool {
        let records = self.records();
        let carried = (0..records.count()).all(|position| {
            records.get(position).is_some_and(|record| {
                !matches!(
                    record.value.target,
                    Target::Foreign { .. }
                        | Target::Shared(_)
                        | Target::Private(_)
                        | Target::Snapshot { .. }
                )
            })
        });
        carried && records.count() + more <= memory_object::RECORDS
    }

    pub(crate) const fn placement_cursor(&self) -> u64 {
        self.counter
    }

    pub(crate) fn unshare(&mut self, context: &mut ThreadContext, placement: u64) {
        let mut position = 0;
        while let Some(record) = self.records().get(position) {
            let Target::Shared(page) = record.value.target else {
                position += 1;
                continue;
            };
            let at = record.extent.first() * PAGE_SIZE;
            let flush = match self.shared[page as usize].take() {
                Some(frame) => match self.address.clear_frame(at, frame.frame()) {
                    Ok(flush) => flush,
                    Err(MapError::NotMapped(_)) => Flush::none(),
                    Err(reason) => panic!("a shared page refused to clear: {reason}"),
                },
                None => Flush::none(),
            };
            let removed = self.records().remove(record.extent);
            assert!(removed.is_ok(), "a shared record vanished");
            self.address
                .prune(at, record.extent.pages() * PAGE_SIZE, flush)
                .wait(context);
        }
        self.counter = placement;
    }

    // The frames a copy into another world takes, the state each object is copied in, and each
    // sealed executable object's pages with the world whose quota it was charged to.
    pub(crate) fn plan_copy(
        &mut self,
        context: &mut ThreadContext,
        (from, to): (&World, &World),
    ) -> Option<CopyPlan> {
        let template = self.template();
        let records = self.records();
        let private = template
            .filter(|_| to.scheduler_path().contains(from.node()))
            .and_then(|(at, memory)| {
                let aliased = (0..records.count()).any(|position| {
                    records.get(position).is_some_and(|record| {
                        matches!(record.value.target,
                    Target::Object { memory: other, .. } if other == memory)
                    })
                });
                if aliased {
                    return None;
                }
                let source = Source::acquire(from, memory)?;
                source
                    .shares_colour(context, to.arena())
                    .then_some((at, source))
            });
        let mut plan = CopyPlan {
            frames: 0,
            states: [None; memory_object::RECORDS],
            private,
        };
        let mut seen = [None; memory_object::RECORDS];
        let mut footprint = UserTableFootprint::default();
        for position in 0..records.count() {
            let record = records.get(position)?;
            let (memory, template) = match record.value.target {
                Target::Object { memory, .. } => (memory, false),
                Target::Template(memory) => (memory, true),
                _ => continue,
            };
            let tables = footprint.extend(record.extent.first(), record.extent.pages())?;
            plan.frames = plan.frames.checked_add(tables)?;
            if plan.private.as_ref().is_some_and(|(at, _)| *at == position) {
                plan.frames = plan.frames.checked_add(1)?;
                continue;
            }
            if seen.contains(&Some((memory, template))) {
                continue;
            }
            seen[position] = Some((memory, template));
            let object = from.memories.hold(memory)?;
            plan.frames = plan
                .frames
                .checked_add(MemoryPool::frames_for(1)?)?
                .checked_add(MemoryObject::frames_for(object.pages(), 0)?)?;
            let state = if template {
                ObjectState::Writable
            } else {
                object.state()
            };
            plan.states[position] = Some(match state {
                ObjectState::Writable => CopyState::Writable,
                ObjectState::SealedRead => CopyState::Read,
                ObjectState::SealedExec => CopyState::Execute(object.charged()?, object.pages()),
            });
        }
        Some(plan)
    }

    // Every object this space maps is copied once into `to`, sealed as `plan` saw it, and every
    // record is rebuilt at its address in `address`; sealed executable copies are charged where
    // their originals were, which the caller has debited. A refused copy is cleared before it
    // returns.
    pub(crate) fn copy_into(
        &mut self,
        context: &mut ThreadContext,
        (from, to): (&World, &World),
        earmark: &mut Earmark,
        address: AddressSpace,
        plan: &mut CopyPlan,
    ) -> Result<Self, MapError> {
        let mut copy = Self::new(address, to.placement_seed(), earmark);
        let mut copies = [None; memory_object::RECORDS];
        for position in 0..self.records().count() {
            let Some(record) = self.records().get(position) else {
                break;
            };
            let target = match record.value.target {
                Target::Template(_)
                    if plan.private.as_ref().is_some_and(|(at, _)| *at == position) =>
                {
                    let (_, source) = plan
                        .private
                        .take()
                        .unwrap_or_else(|| panic!("the planned private page disappeared"));
                    let spare = earmark
                        .split(1)
                        .unwrap_or_else(|| panic!("a private page outran its earmark"));
                    let slot = copy
                        .put_private(PrivatePage::Shared { source, spare })
                        .unwrap_or_else(|| panic!("a copied private page outran its slots"));
                    Target::Private(slot)
                }
                Target::Object { memory, .. } | Target::Template(memory) => {
                    let (first, template) = match record.value.target {
                        Target::Object { first, .. } => (first, false),
                        _ => (0, true),
                    };
                    let original = (memory, template);
                    let found = copies
                        .iter()
                        .flatten()
                        .find(|(key, _)| *key == original)
                        .map(|&(_, copied)| copied);
                    let copied = match found {
                        Some(copied) => {
                            let acquired = to.memories.acquire(copied).is_ok();
                            assert!(acquired, "a copied object lost its first record");
                            copied
                        }
                        None => {
                            let Some(state) = plan.states[position] else {
                                panic!("a copy met an object its plan did not see");
                            };
                            let copied = copy_object(context, (from, to), earmark, memory, state);
                            copies[position] = Some((original, copied));
                            copied
                        }
                    };
                    if record.value.access == UserAccess::Write {
                        let Some(object) = to.memories.hold(copied) else {
                            panic!("a copied object went before its record");
                        };
                        assert!(
                            object.acquire_writer().is_ok(),
                            "a writable copy refused its writer"
                        );
                    }
                    Target::Object {
                        memory: copied,
                        first,
                    }
                }
                Target::Reserved | Target::Guard => record.value.target,
                Target::Foreign { .. }
                | Target::Shared(_)
                | Target::Private(_)
                | Target::Snapshot { .. } => {
                    panic!("a staged space held a record no copy carries")
                }
            };
            let mapping = Mapping {
                access: record.value.access,
                target,
            };
            let inserted = copy.records().insert(record.extent, mapping);
            assert!(inserted.is_ok(), "a copied record set refused a record");
        }
        for position in 0..copy.records().count() {
            let Some(record) = copy.records().get(position) else {
                break;
            };
            let at = record.extent.first() * PAGE_SIZE;
            let filled = match record.value.target {
                Target::Object { .. } => copy.fill(context, to, earmark, at),
                Target::Private(slot) => copy
                    .private
                    .get(0)
                    .and_then(|pages| pages.0.get(usize::from(slot)))
                    .and_then(Option::as_ref)
                    .unwrap_or_else(|| panic!("a private mapping lost its page"))
                    .fill(context, &mut copy.address, earmark, at),
                _ => continue,
            };
            if let Err(reason) = filled {
                copy.clear(context, to);
                if let Err(failure) = copy.address().reclaim(None) {
                    panic!("a refused copy refused its table cleanup: {failure}");
                }
                return Err(reason);
            }
        }
        Ok(copy)
    }

    fn object_record(&mut self, at: u64) -> Option<(Extent, UserAccess, Local<MemoryObject>, u32)> {
        let record = self.records().covering(Extent::new(at / PAGE_SIZE, 1)?)?;
        match record.value.target {
            Target::Object { memory, first } => {
                Some((record.extent, record.value.access, memory, first))
            }
            _ => None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct CopyPlan {
    pub(crate) frames: u32,
    states: [Option<CopyState>; memory_object::RECORDS],
    private: Option<(usize, Source)>,
}

#[derive(Clone, Copy, Debug)]
enum CopyState {
    Writable,
    Read,
    Execute(NodeRef, u32),
}

impl CopyPlan {
    pub(crate) fn charges(&self) -> impl Iterator<Item = (NodeRef, u32)> + Clone {
        self.states.iter().filter_map(|state| match *state {
            Some(CopyState::Execute(payer, pages)) => Some((payer, pages)),
            _ => None,
        })
    }
}

// A fresh object in `to` with the contents of `memory` in `from`, in the state its plan debited for.
fn copy_object(
    context: &mut ThreadContext,
    (from, to): (&World, &World),
    earmark: &mut Earmark,
    memory: Local<MemoryObject>,
    state: CopyState,
) -> Local<MemoryObject> {
    if let CopyState::Execute(payer, pages) = state
        && let Some(object) = MemoryObject::inherit_executable(from, to, memory, (payer, pages))
    {
        return to.memories.insert(earmark, || object);
    }
    let Some(original) = from.memories.hold(memory) else {
        panic!("a staged record outlived the object it holds");
    };
    let object = original.copy_into(earmark);
    let sealed = match state {
        CopyState::Writable => Ok(()),
        CopyState::Read => object.seal_charged(context, None),
        CopyState::Execute(payer, _) => object.seal_charged(context, Some(payer)),
    };
    assert!(sealed.is_ok(), "a fresh copy refused its seal");
    let object = object.into_backing();
    to.memories.insert(earmark, || object)
}

fn release(world: &World, mapping: Mapping) {
    match mapping.target {
        Target::Object { memory, .. } => {
            if mapping.access == UserAccess::Write {
                let Some(object) = world.memories.hold(memory) else {
                    panic!("a writable mapping outlived the object it holds");
                };
                object.release_writer();
            }
            memory::release(world, memory);
        }
        Target::Template(memory) => memory::release(world, memory),
        Target::Snapshot { object, .. } => {
            let owner = crate::world::registry::hold(object.world)
                .unwrap_or_else(|| panic!("a snapshot mapping outlived its ancestor"));
            memory::release(&owner, object.memory);
        }
        Target::Foreign { object, claim, .. } => {
            let Some(object) = object.reach() else {
                panic!("a foreign mapping outlived the object it maps");
            };
            if mapping.access == UserAccess::Write {
                object.release_writer();
            }
            object.vacate(claim);
        }
        Target::Private(_) | Target::Shared(_) | Target::Guard | Target::Reserved => {}
    }
}
