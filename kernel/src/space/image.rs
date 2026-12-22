use memory_object::snapshot::{self, Access, Origin, WORKING_WORDS};
use memory_object::{Extent, ObjectState, RECORDS, Seal};
use native_abi::ring::status;
use world_tree::NodeRef;
use wost::arch::current::paging::{AddressSpace, MapError, UserAccess};
use wost::mm::pool::{self, Earmark};
use wost::mm::slab::{Blank, Hold};
use x86_paging::{Flags, PAGE_SIZE, UserTableFootprint};

use super::{CopyState, Mapping, Page, PrivatePage, Source, Space, Target, copy_object, release};
use crate::arena::{Local, Pages};
use crate::memory::{self, COPY_CHUNK, Foreign, Kind, MemoryObject};
use crate::thread::ThreadContext;
use crate::world::{self, MemoryPool, World, registry};

mod archive;

#[derive(Debug)]
pub(crate) struct Image {
    owner: NodeRef,
    records: Pages<Records>,
    accessed: Pages<Bitmap>,
    held: Pages<Held>,
    // Where the space's next placement draws from, for a clone that is the same world.
    placement: u64,
}

// Each captured object beside the owner's sealed copy of it.
#[derive(Debug)]
struct Held([Option<(Local<MemoryObject>, Local<MemoryObject>)>; HELD]);

pub(crate) const HELD: usize = 64;

impl Blank for Held {
    const BLANK: Self = Self([None; HELD]);
}

#[derive(Debug)]
struct Records([Option<Saved>; RECORDS]);

impl Blank for Records {
    const BLANK: Self = Self([None; RECORDS]);
}

#[derive(Clone, Copy, Debug)]
struct Saved {
    extent: Extent,
    access: UserAccess,
    backing: Backing,
}

#[derive(Clone, Copy, Debug)]
enum Backing {
    Object {
        memory: Local<MemoryObject>,
        first: u32,
        state: ObjectState,
    },
    Alias {
        position: usize,
        first: u32,
    },
    Private(Local<MemoryObject>),
    Shared(Page),
    Guard,
    Reserved,
}

const BITS: u64 = WORKING_WORDS as u64 * u64::BITS as u64;

#[derive(Debug)]
struct Bitmap([u64; WORKING_WORDS]);

impl Blank for Bitmap {
    const BLANK: Self = Self([0; WORKING_WORDS]);
}

fn working_word_mut(accessed: &mut Pages<Bitmap>, page: u64) -> Option<&mut u64> {
    let (block, word) = snapshot::working_word(page)?;
    accessed.get_mut(block)?.0.get_mut(word)
}

fn working_word(accessed: &Pages<Bitmap>, page: u64) -> Option<u64> {
    let (block, word) = snapshot::working_word(page)?;
    accessed.get(block)?.0.get(word).copied()
}

fn permission(access: UserAccess) -> Access {
    match access {
        UserAccess::Read => Access::Read,
        UserAccess::Write => Access::Write,
        UserAccess::Execute => Access::Execute,
    }
}

fn check_mapping(
    extent: Extent,
    access: UserAccess,
    first: u32,
    pages: u32,
    state: ObjectState,
) -> Result<(), u32> {
    snapshot::admits(state, permission(access), first, extent.pages(), pages)
        .then_some(())
        .ok_or(status::BAD_BUFFER)
}

impl Saved {
    fn check_alias(self, object: &MemoryObject, first: u32) -> Result<(), u32> {
        check_mapping(
            self.extent,
            self.access,
            first,
            object.pages(),
            object.state(),
        )
    }
}

impl Image {
    fn page(&self, address: u64) -> Option<(Local<MemoryObject>, Extent, snapshot::PageSource)> {
        if !address.is_multiple_of(PAGE_SIZE) {
            return None;
        }
        let page = Extent::new(address / PAGE_SIZE, 1)?;
        let records = &self.records.get(0)?.0;
        let record = records.iter().flatten().find(|r| r.extent.contains(page))?;
        let (memory, source) = match record.backing {
            Backing::Object { memory, first, .. } => (memory, snapshot::PageSource::Object(first)),
            Backing::Alias { position, first } => {
                let Backing::Object { memory, .. } = records.get(position)?.as_ref()?.backing
                else {
                    return None;
                };
                (memory, snapshot::PageSource::Alias(first))
            }
            Backing::Private(memory) => (memory, snapshot::PageSource::Private),
            Backing::Shared(_) | Backing::Guard | Backing::Reserved => return None,
        };
        Some((memory, record.extent, source))
    }

    // The object that holds the page at `address`, sealed, and the page's offset in it.
    pub(crate) fn sealed_page(
        &self,
        owner: &World,
        address: u64,
    ) -> Result<(Hold<MemoryObject>, u64), u32> {
        if self.owner != owner.node() {
            return Err(status::DENIED);
        }
        let (memory, extent, source) = self.page(address).ok_or(status::BAD_BUFFER)?;
        let object = owner.memories.hold(memory).ok_or(status::DEAD)?;
        if object.state() == ObjectState::Writable {
            return Err(status::DENIED);
        }
        let offset = source
            .offset(address, extent, object.pages())
            .ok_or(status::BAD_BUFFER)?;
        Ok((object, offset))
    }

    pub(crate) fn diff(
        &self,
        owner: &World,
        other: &Self,
        address: u64,
    ) -> Result<(usize, usize), u32> {
        let (left, start) = self.sealed_page(owner, address)?;
        let (right, base) = other.sealed_page(owner, address)?;
        let mut diff = snapshot::PageDiff::new();
        let mut a = [0; COPY_CHUNK];
        let mut b = [0; COPY_CHUNK];
        while let Some(at) = diff.offset() {
            if !left.read(start + at as u64, &mut a) || !right.read(base + at as u64, &mut b) {
                return Err(status::BAD_BUFFER);
            }
            diff = diff.step(at, &a, &b).ok_or(status::BAD_BUFFER)?;
        }
        diff.finish().ok_or(status::BAD_BUFFER)
    }

    fn sealed_at(&self, extent: Extent) -> Option<(Local<MemoryObject>, snapshot::Sealed)> {
        let records = &self.records.get(0)?.0;
        records.iter().enumerate().find_map(|(index, slot)| {
            let record = slot.as_ref()?;
            let backing = match record.backing {
                Backing::Alias { position, .. } => {
                    records[..index].get(position)?.as_ref()?.backing
                }
                backing => backing,
            };
            let Backing::Object { memory, state, .. } = backing else {
                return None;
            };
            Some((memory, snapshot::Sealed::at(extent, record.extent, state)?))
        })
    }

    fn matching(
        &self,
        owner: &World,
        extent: Extent,
        source: &MemoryObject,
    ) -> Option<Local<MemoryObject>> {
        let (local, seal) = self.sealed_at(extent)?;
        let saved = owner.memories.hold(local)?;
        let mut check =
            seal.compare(source.state(), saved.state(), source.bytes(), saved.bytes())?;
        let mut a = [0; COPY_CHUNK];
        let mut b = [0; COPY_CHUNK];
        while let Some(at) = check.offset() {
            if !source.read(at, &mut a) || !saved.read(at, &mut b) {
                return None;
            }
            check = check.step(at, &a, &b)?;
        }
        Some(local)
    }

    pub(crate) fn capture(
        context: &mut ThreadContext,
        from: &World,
        permit: &world::MappingPermit<'_>,
        owner: &World,
        space: &mut Space,
        preceding: Option<&Self>,
    ) -> Result<Self, u32> {
        assert!(
            permit.belongs_to(from.node()) && permit.is_exclusive(),
            "a space image captured without exclusive mapping admission"
        );
        if world::root() != Some(owner.node()) || !from.scheduler_path().contains(owner.node()) {
            return Err(status::DENIED);
        }
        let mut pages = 0u64;
        for position in 0..space.records().count() {
            let record = space.records().get(position).ok_or(status::DEAD)?;
            match record.value.target {
                Target::Object { .. } | Target::Snapshot { .. } | Target::Private(_) => {
                    pages = pages
                        .checked_add(record.extent.pages())
                        .ok_or(status::LIMIT)?;
                }
                Target::Shared(_) | Target::Reserved | Target::Guard => {}
                Target::Foreign { .. } | Target::Template(_) => return Err(status::DENIED),
            }
        }
        let blocks = u32::try_from(pages.div_ceil(BITS)).map_err(|_| status::LIMIT)?;
        let frames = Pages::<Records>::frames_for(1) + Pages::<Bitmap>::frames_for(blocks);
        let mut earmark =
            pool::earmark(context, owner.arena(), frames).map_err(|_| status::NO_MEMORY)?;
        let mut image = Self {
            owner: owner.node(),
            records: Pages::build(&mut earmark, 1),
            accessed: Pages::build(&mut earmark, blocks),
            held: Pages::EMPTY,
            placement: space.placement_cursor(),
        };
        let records = image.records.get_mut(0).ok_or(status::DEAD)?;
        let mut page = 0;
        for (position, slot) in records.0.iter_mut().enumerate() {
            let Some(record) = space.records().get(position) else {
                break;
            };
            let target = record.value.target;
            if matches!(
                target,
                Target::Object { .. } | Target::Snapshot { .. } | Target::Private(_)
            ) {
                for at in record.extent.first()..record.extent.end() {
                    let (_, flags) = space.address.lookup(at * PAGE_SIZE).ok_or(status::BUSY)?;
                    if flags.contains(Flags::ACCESSED) {
                        let word =
                            working_word_mut(&mut image.accessed, page).ok_or(status::LIMIT)?;
                        *word = snapshot::mark(*word, page);
                    }
                    page += 1;
                }
            }
            let backing = match target {
                Target::Object { memory, first } => {
                    if let Some(position) = space.records().first_of(memory.to_bits(), position) {
                        Backing::Alias { position, first }
                    } else {
                        let source = from.memories.hold(memory).ok_or(status::DEAD)?;
                        if source.kind() != Kind::Sealable {
                            return Err(status::DENIED);
                        }
                        let state = source.state();
                        if state == ObjectState::Writable {
                            exclusive(context, from, permit, space, memory)?;
                        }
                        let alone = source.foreign_capacity() == 0
                            && from.memories.strong_count(memory) == Some(1);
                        let origin = Origin::captured(
                            state,
                            permission(record.value.access),
                            first,
                            record.extent.pages(),
                            source.pages(),
                            alone,
                        );
                        let seal = origin.seal();
                        if origin == Origin::Initializer {
                            Backing::Private(duplicate(
                                context, from, owner, memory, 1, seal, owner,
                            )?)
                        } else {
                            let same = source
                                .borrowed_from(owner.node())
                                .or_else(|| preceding?.matching(owner, record.extent, &source));
                            let saved = if let Some(local) = same {
                                owner.memories.acquire(local).map_err(|_| status::LIMIT)?;
                                local
                            } else {
                                duplicate(
                                    context,
                                    from,
                                    owner,
                                    memory,
                                    source.pages(),
                                    seal,
                                    owner,
                                )?
                            };
                            Backing::Object {
                                memory: saved,
                                first,
                                state,
                            }
                        }
                    }
                }
                Target::Snapshot { object, first } if object.world == owner.node() => {
                    let state = object.reach().ok_or(status::DEAD)?.state();
                    owner
                        .memories
                        .acquire(object.memory)
                        .map_err(|_| status::LIMIT)?;
                    Backing::Object {
                        memory: object.memory,
                        first,
                        state,
                    }
                }
                Target::Private(slot) => {
                    let page = space.private(slot).ok_or(status::DEAD)?;
                    Backing::Private(save_private(context, owner, page)?)
                }
                Target::Shared(page) => Backing::Shared(page),
                Target::Guard => Backing::Guard,
                Target::Reserved => Backing::Reserved,
                _ => return Err(status::DENIED),
            };
            *slot = Some(Saved {
                extent: record.extent,
                access: record.value.access,
                backing,
            });
        }
        Ok(image)
    }

    // The index of the owner's copy of a read-only object a handle of the captured process names.
    pub(crate) fn hold_sealed(
        &mut self,
        context: &mut ThreadContext,
        owner: &World,
        from: &World,
        space: &mut Space,
        memory: Local<MemoryObject>,
    ) -> Result<u8, u32> {
        if self.held.get(0).is_none() {
            let mut earmark = pool::earmark(context, owner.arena(), Pages::<Held>::frames_for(1))
                .map_err(|_| status::NO_MEMORY)?;
            self.held = Pages::build(&mut earmark, 1);
        }
        let held = &mut self.held.get_mut(0).ok_or(status::DEAD)?.0;
        let index = held
            .iter()
            .position(|slot| slot.is_none_or(|(source, _)| source == memory))
            .ok_or(status::LIMIT)?;
        if held[index].is_none() {
            let source = from.memories.hold(memory).ok_or(status::DEAD)?;
            let mapped = space
                .memory_record(memory)
                .and_then(|record| self.records.get(0)?.0.get(usize::from(record))?.as_ref())
                .and_then(|record| match record.backing {
                    Backing::Object { memory, .. } => Some(memory),
                    _ => None,
                });
            let saved = if let Some(saved) = mapped.or_else(|| source.borrowed_from(owner.node())) {
                owner.memories.acquire(saved).map_err(|_| status::LIMIT)?;
                saved
            } else {
                let state = ObjectState::SealedRead;
                duplicate(context, from, owner, memory, source.pages(), state, owner)?
            };
            held[index] = Some((memory, saved));
        }
        u8::try_from(index).map_err(|_| status::LIMIT)
    }

    pub(crate) fn restore_sealed(
        &self,
        context: &mut ThreadContext,
        owner: &World,
        to: &World,
        index: u8,
    ) -> Result<Local<MemoryObject>, u32> {
        let (_, memory) = self
            .held
            .get(0)
            .and_then(|held| *held.0.get(usize::from(index))?)
            .ok_or(status::BAD_BUFFER)?;
        if let Some(object) = MemoryObject::inherit_sealed(owner, to, memory) {
            let mut earmark =
                MemoryPool::earmark(context, to.arena(), 1).map_err(|_| status::NO_MEMORY)?;
            return Ok(to.memories.insert(&mut earmark, || object));
        }
        let pages = owner.memories.hold(memory).ok_or(status::DEAD)?.pages();
        let state = ObjectState::SealedRead;
        duplicate(context, owner, to, memory, pages, state, owner)
    }

    pub(crate) fn restore(
        &self,
        context: &mut ThreadContext,
        owner: &World,
        to: &World,
        (isolated, goes_on): (bool, bool),
    ) -> Result<(Space, Earmark), u32> {
        if self.owner != owner.node() || !to.scheduler_path().contains(self.owner) {
            return Err(status::DENIED);
        }
        let records = self.records.get(0).ok_or(status::DEAD)?;
        let mut frames = AddressSpace::user_root_tables(isolated)
            .and_then(|n| n.checked_add(Space::frames_for()))
            .ok_or(status::NO_MEMORY)?;
        let mut footprint = UserTableFootprint::default();
        for record in records.0.iter().flatten() {
            if !matches!(record.backing, Backing::Guard | Backing::Reserved) {
                let tables = footprint
                    .extend(record.extent.first(), record.extent.pages())
                    .ok_or(status::LIMIT)?;
                frames = frames.checked_add(tables).ok_or(status::NO_MEMORY)?;
            }
        }
        let mut tables =
            pool::earmark(context, to.arena(), frames).map_err(|_| status::NO_MEMORY)?;
        let address = if isolated {
            AddressSpace::for_user_isolated(&mut tables)
        } else {
            AddressSpace::for_user(&mut tables)
        }
        .map_err(|_| status::NO_MEMORY)?;
        let mut space = Space::new(address, to.placement_seed(), &mut tables);
        if goes_on {
            space.counter = self.placement;
        }
        let mut restore = Restore {
            context,
            owner,
            to,
            tables: &mut tables,
            accessed: &self.accessed,
            page: 0,
        };
        for &record in records.0.iter().flatten() {
            if let Err(reason) = restore.install(&mut space, record) {
                space.clear(context, to);
                if let Err(error) = space.address.reclaim(None) {
                    panic!("an unpublished snapshot space refused reclamation: {error}");
                }
                return Err(reason);
            }
        }
        Ok((space, tables))
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        let owner =
            registry::hold(self.owner).unwrap_or_else(|| panic!("the snapshot owner disappeared"));
        if let Some(records) = self.records.get_mut(0) {
            for record in records.0.iter().flatten() {
                if let Backing::Object { memory, .. } | Backing::Private(memory) = record.backing {
                    memory::release(&owner, memory);
                }
            }
        }
        if let Some(held) = self.held.get_mut(0) {
            for (_, memory) in held.0.iter().flatten() {
                memory::release(&owner, *memory);
            }
        }
    }
}

impl Space {
    pub(crate) fn memory_record(&mut self, memory: Local<MemoryObject>) -> Option<u8> {
        u8::try_from(self.records().first_of(memory.to_bits(), RECORDS)?).ok()
    }

    pub(crate) fn record_memory(&mut self, index: u8) -> Option<Local<MemoryObject>> {
        let record = self.records().get(usize::from(index))?;
        let Target::Object { memory, .. } = record.value.target else {
            return None;
        };
        (self.memory_record(memory)? == index).then_some(memory)
    }
}

fn exclusive(
    context: &mut ThreadContext,
    from: &World,
    permit: &world::MappingPermit<'_>,
    space: &Space,
    memory: Local<MemoryObject>,
) -> Result<(), u32> {
    let mut last = None;
    while let Some(key) = from.processes.after(last) {
        last = Some(key);
        let process = from.processes.hold(key).ok_or(status::BUSY)?;
        if process.is_ending() {
            return Err(status::BUSY);
        }
        if process.launch().root == space.address.root() {
            continue;
        }
        let shared = process
            .with_space(context, permit, |_, other| {
                other.memory_record(memory).is_some()
            })
            .ok_or(status::BUSY)?;
        if shared {
            return Err(status::DENIED);
        }
    }
    Ok(())
}

fn reserve(context: &mut ThreadContext, world: &World, pages: u32) -> Result<Earmark, u32> {
    let frames = MemoryPool::frames_for(1)
        .and_then(|pool| pool.checked_add(MemoryObject::frames_for(pages, 0)?))
        .ok_or(status::NO_MEMORY)?;
    pool::earmark(context, world.arena(), frames).map_err(|_| status::NO_MEMORY)
}

fn duplicate(
    context: &mut ThreadContext,
    from: &World,
    to: &World,
    memory: Local<MemoryObject>,
    pages: u32,
    state: ObjectState,
    payer: &World,
) -> Result<Local<MemoryObject>, u32> {
    let mut earmark = reserve(context, to, pages)?;
    let state = match state {
        ObjectState::Writable => CopyState::Writable,
        ObjectState::SealedRead => CopyState::Read,
        ObjectState::SealedExec => {
            payer.code.debit(pages).map_err(|_| status::NO_QUOTA)?;
            CopyState::Execute(payer.node(), pages)
        }
    };
    Ok(copy_object(
        context,
        (from, to),
        &mut earmark,
        memory,
        state,
    ))
}

fn defer_writable(
    context: &mut ThreadContext,
    owner: &World,
    to: &World,
    memory: Local<MemoryObject>,
    pages: u32,
) -> Result<Local<MemoryObject>, u32> {
    let mut earmark = reserve(context, to, pages)?;
    let copy = MemoryObject::copy_deferred(owner, memory, &mut earmark).ok_or(status::LIMIT)?;
    Ok(to.memories.insert(&mut earmark, || copy))
}

fn save_private(
    context: &mut ThreadContext,
    owner: &World,
    page: &PrivatePage,
) -> Result<Local<MemoryObject>, u32> {
    let mut earmark = reserve(context, owner, 1)?;
    let object = MemoryObject::new(&mut earmark, Kind::Sealable, 1, 0);
    object.acquire_writer().map_err(|_| status::BUSY)?;
    let mut chunk = [0; COPY_CHUNK];
    let copied = (0..PAGE_SIZE as usize).step_by(chunk.len()).all(|offset| {
        page.read_at(context, offset, &mut chunk) && object.write(offset as u64, &chunk)
    });
    object.release_writer();
    if !copied {
        return Err(status::BAD_BUFFER);
    }
    object
        .seal(context, Seal::Read, None)
        .map_err(|_| status::BUSY)?;
    let object = object.into_backing();
    Ok(owner.memories.insert(&mut earmark, || object))
}

struct Restore<'a> {
    context: &'a mut ThreadContext,
    owner: &'a World,
    to: &'a World,
    tables: &'a mut Earmark,
    accessed: &'a Pages<Bitmap>,
    page: u64,
}

impl Restore<'_> {
    fn install(&mut self, space: &mut Space, record: Saved) -> Result<(), u32> {
        let target = match record.backing {
            Backing::Object {
                memory,
                first,
                state,
            } => self.object(space, record, memory, first, Origin::Object(state))?,
            Backing::Alias { position, first } => {
                let prior = space.records().get(position).ok_or(status::DEAD)?;
                match prior.value.target {
                    Target::Object { memory, .. } => {
                        let object = self.to.memories.hold(memory).ok_or(status::DEAD)?;
                        record.check_alias(&object, first)?;
                        self.to
                            .memories
                            .acquire(memory)
                            .map_err(|_| status::LIMIT)?;
                        Target::Object { memory, first }
                    }
                    Target::Snapshot { object, .. } => {
                        let source = self
                            .owner
                            .memories
                            .hold(object.memory)
                            .ok_or(status::DEAD)?;
                        record.check_alias(&source, first)?;
                        self.owner
                            .memories
                            .acquire(object.memory)
                            .map_err(|_| status::LIMIT)?;
                        Target::Snapshot { object, first }
                    }
                    _ => return Err(status::DENIED),
                }
            }
            Backing::Private(memory) => {
                self.object(space, record, memory, 0, Origin::Initializer)?
            }
            Backing::Guard => Target::Guard,
            Backing::Reserved => Target::Reserved,
            Backing::Shared(page) => Target::Shared(page),
        };
        if let Target::Object { memory, .. } = target
            && record.access == UserAccess::Write
            && !self
                .to
                .memories
                .hold(memory)
                .is_some_and(|object| object.acquire_writer().is_ok())
        {
            memory::release(self.to, memory);
            return Err(status::BUSY);
        }
        let mapping = Mapping {
            access: record.access,
            target,
        };
        if space.records().insert(record.extent, mapping).is_err() {
            release(self.to, mapping);
            return Err(status::NO_ADDRESS);
        }
        let at = record.extent.first() * PAGE_SIZE;
        match target {
            Target::Object { memory, first } => {
                let object = self.to.memories.hold(memory).ok_or(status::DEAD)?;
                if object.state() == ObjectState::SealedExec || object.has_deferred_copy() {
                    self.prefetch(&object, first, record.extent.pages())?;
                }
                space.fill_from(
                    self.context,
                    &object,
                    self.tables,
                    record.extent,
                    record.access,
                    first,
                )
            }
            Target::Snapshot { object, first } => {
                let source = self
                    .owner
                    .memories
                    .hold(object.memory)
                    .ok_or(status::DEAD)?;
                self.prefetch(&source, first, record.extent.pages())?;
                space.fill_from(
                    self.context,
                    &source,
                    self.tables,
                    record.extent,
                    record.access,
                    first,
                )
            }
            Target::Private(slot) => {
                let private = space
                    .private
                    .get(0)
                    .and_then(|pages| pages.0.get(usize::from(slot)))
                    .and_then(Option::as_ref)
                    .ok_or(status::DEAD)?;
                let word = working_word(self.accessed, self.page).ok_or(status::LIMIT)?;
                if snapshot::accessed(word, self.page)
                    && !private.read_at(self.context, 0, &mut [0])
                {
                    return Err(status::BAD_BUFFER);
                }
                private.fill(self.context, &mut space.address, self.tables, at)
            }
            _ => return Ok(()),
        }
        .map_err(|error| match error {
            MapError::OutOfMemory => status::NO_MEMORY,
            _ => status::NO_ADDRESS,
        })?;
        self.page += record.extent.pages();
        Ok(())
    }

    fn prefetch(&self, image: &MemoryObject, first: u32, pages: u64) -> Result<(), u32> {
        let end = self.page.checked_add(pages).ok_or(status::LIMIT)?;
        let mut page = self.page;
        while page < end {
            let word = working_word(self.accessed, page).ok_or(status::LIMIT)?;
            let next = end.min((page | 63).saturating_add(1));
            if word != 0 {
                for hot in (page..next).filter(|&i| snapshot::accessed(word, i)) {
                    let offset = u64::from(first) + (hot - self.page);
                    if !image.read(offset * PAGE_SIZE, &mut [0]) {
                        return Err(status::BAD_BUFFER);
                    }
                }
            }
            page = next;
        }
        Ok(())
    }

    fn object(
        &mut self,
        space: &mut Space,
        record: Saved,
        memory: Local<MemoryObject>,
        first: u32,
        origin: Origin,
    ) -> Result<Target, u32> {
        let image = self.owner.memories.hold(memory).ok_or(status::DEAD)?;
        let eligible = matches!(
            origin,
            Origin::Initializer | Origin::Object(ObjectState::SealedRead)
        ) && image.within(self.to.colours());
        let plan = origin
            .restore(
                image.state(),
                permission(record.access),
                first,
                record.extent.pages(),
                image.pages(),
                eligible,
            )
            .ok_or(status::DENIED)?;
        match plan {
            snapshot::Restore::ShareRead => {
                self.owner
                    .memories
                    .acquire(memory)
                    .map_err(|_| status::LIMIT)?;
                let object = Foreign {
                    world: self.owner.node(),
                    memory,
                };
                Ok(Target::Snapshot { object, first })
            }
            snapshot::Restore::CopyOnWrite => {
                let source = Source::acquire(self.owner, memory).ok_or(status::LIMIT)?;
                let spare = pool::earmark(self.context, self.to.arena(), 1)
                    .map_err(|_| status::NO_MEMORY)?;
                let slot = space
                    .put_private(PrivatePage::Shared { source, spare })
                    .ok_or(status::LIMIT)?;
                Ok(Target::Private(slot))
            }
            snapshot::Restore::Copy(state) => {
                let memory = if origin == Origin::Object(ObjectState::Writable)
                    && image.within(self.to.colours())
                {
                    defer_writable(self.context, self.owner, self.to, memory, image.pages())?
                } else {
                    duplicate(
                        self.context,
                        self.owner,
                        self.to,
                        memory,
                        image.pages(),
                        state,
                        self.owner,
                    )?
                };
                Ok(Target::Object { memory, first })
            }
        }
    }
}
