use core::sync::atomic::{AtomicU64, Ordering};

mod dma;
mod quota;

use core::ops::Deref;

use dma_loan::{Access, Mapper, PrepareRefusal};
use memory_object::{
    MapperEvent, MapperRefusal, MapperSlot, MapperState, ObjectState, Seal, StateRefusal, StateWord,
};
use native_abi::Rights;
use native_abi::limits::MAPPERS;
use native_abi::ring::status;
use world_tree::{Admission, NodeRef, Progress};
use wost::arch::current::paging::{Flush, FrameRef};
use wost::mm::pool::{self, ArenaFrame, ColourMask, Earmark, FrameKind, SealedFrame};
use wost::mm::slab::{Blank, Hold, Released, Removal};
use wost::mm::{DmaSegment, Sealing, SharedBytes};
use wost::sync::{Leaf, SpinLock};
use x86_paging::PAGE_SIZE;

pub(crate) use dma::{BLOCKS as DMA_SEGMENT_BLOCKS, Segments};
pub(crate) use quota::CodeQuota;

use crate::arena::{Local, Pages};
use crate::object::{ObjectRef, ObjectType};
use crate::process::ProcessRef;
use crate::rank;
use crate::space::{Absent, CowStep};
use crate::thread::ThreadContext;
use crate::world::{MappingPermit, World, registry};

const PER_BLOCK: u32 = 64;

const PAGE_BYTES: usize = PAGE_SIZE as usize;
pub(crate) const COPY_CHUNK: usize = memory_object::snapshot::CHUNK;

const _: () = assert!(
    PAGE_BYTES.is_multiple_of(COPY_CHUNK),
    "a copy's chunks tile every page"
);

// A world's chain of objects left for the reaper, empty.
pub(crate) const NO_OBJECT: u64 = u64::MAX;

// An object of another world, named weakly: it keeps nothing alive there.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Foreign {
    pub(crate) world: NodeRef,
    pub(crate) memory: Local<MemoryObject>,
}

impl Foreign {
    // The object and its world's record, held for one operation while that world is live or dying.
    pub(crate) fn reach(self) -> Option<Reached> {
        let world = registry::hold(self.world)?;
        let object = world.memories.hold(self.memory)?;
        Some(Reached {
            object,
            _world: world,
        })
    }

    // As `reach`, refused once the object's last reference went, so a mapper cannot keep a
    // condemned object from ending.
    pub(crate) fn reach_referenced(self) -> Option<Reached> {
        let world = registry::hold(self.world)?;
        let object = world.memories.hold_referenced(self.memory)?;
        Some(Reached {
            object,
            _world: world,
        })
    }
}

#[derive(Debug)]
pub(crate) struct Source(Foreign);

impl Source {
    pub(crate) fn acquire(owner: &World, memory: Local<MemoryObject>) -> Option<Self> {
        owner.memories.acquire(memory).ok()?;
        Some(Self(Foreign {
            world: owner.node(),
            memory,
        }))
    }

    pub(crate) fn reach(&self) -> Reached {
        self.0
            .reach()
            .unwrap_or_else(|| panic!("a retained source outlived its object"))
    }
}

impl Drop for Source {
    fn drop(&mut self) {
        let world = registry::hold(self.0.world)
            .unwrap_or_else(|| panic!("a retained source outlived its owner"));
        release(&world, self.0.memory);
    }
}

#[derive(Debug)]
pub(crate) struct Reached {
    object: Hold<MemoryObject>,
    _world: Hold<World>,
}

impl Deref for Reached {
    type Target = MemoryObject;

    fn deref(&self) -> &MemoryObject {
        &self.object
    }
}

// A mapper slot as the mapping record in the mapper's space names it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Claim {
    pub(crate) slot: u16,
    pub(crate) generation: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum ClaimRefusal {
    // The object or its world is ending.
    Closed,
    Denied,
    Full,
}

#[derive(Debug)]
struct MapperBlock {
    slots: [Mapper<ProcessRef>; MAPPERS as usize],
}

impl Blank for MapperBlock {
    const BLANK: Self = Self {
        slots: [const {
            Mapper {
                slot: MapperSlot::FREE,
                process: None,
            }
        }; MAPPERS as usize],
    };
}

// The slots other worlds map the object through, prepaid by its creator.
#[derive(Debug)]
struct Mappers {
    block: Pages<MapperBlock>,
    count: u32,
    access: Access<Segments>,
    // Set once the object or its world is ending: no slot is claimed after.
    closed: bool,
    // The next object on its world's chain for the reaper.
    doomed: Option<Local<MemoryObject>>,
}

impl Mappers {
    fn new(count: u32, block: Pages<MapperBlock>) -> Self {
        Self {
            block,
            count,
            access: Access::shared(),
            closed: false,
            doomed: None,
        }
    }

    fn parts(&mut self) -> (&mut Access<Segments>, &mut [Mapper<ProcessRef>]) {
        let slots = if self.count == 0 {
            &mut [][..]
        } else {
            self.block
                .get_mut(0)
                .and_then(|block| block.slots.get_mut(..self.count as usize))
                .unwrap_or_else(|| panic!("a memory object lost its mapper slots"))
        };
        (&mut self.access, slots)
    }

    fn mapper(&mut self, index: usize) -> &mut Mapper<ProcessRef> {
        self.parts()
            .1
            .get_mut(index)
            .unwrap_or_else(|| panic!("a memory object lost mapper slot {index}"))
    }
}

#[derive(Debug)]
enum Frame {
    Writable(ArenaFrame),
    Dma(SharedBytes),
    Sealing(Sealing<SealedFrame>),
    Sealed(SealedFrame),
}

impl Frame {
    fn copy_to(&self, into: &mut ArenaFrame) -> bool {
        match self {
            Self::Writable(frame) => into.copy_words_from(frame, 0..PAGE_BYTES),
            Self::Dma(frame) => frame.copy_to(into),
            Self::Sealing(frame) => frame.copy_to(into),
            Self::Sealed(frame) => frame.copy_to(into),
        }
    }

    fn read_at(&self, offset: usize, bytes: &mut [u8]) -> bool {
        match self {
            Self::Writable(frame) => frame.read_at(offset, bytes),
            Self::Dma(frame) => frame.read_at(offset, bytes),
            Self::Sealing(frame) => frame.read_at(offset, bytes),
            Self::Sealed(frame) => frame.read_at(offset, bytes),
        }
    }
}

#[derive(Debug)]
struct Block {
    frames: [Option<Frame>; PER_BLOCK as usize],
}

impl Blank for Block {
    const BLANK: Self = Self {
        frames: [const { None }; PER_BLOCK as usize],
    };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    // One handle, never duplicated, so a seal can consume it.
    Sealable,
    Shareable,
}

impl Kind {
    pub(crate) const fn rights(self) -> Rights {
        let held = Rights::TRANSFER
            .union(Rights::READ)
            .union(Rights::WRITE)
            .union(Rights::MAP);
        match self {
            Self::Sealable => held,
            Self::Shareable => held.union(Rights::DUPLICATE),
        }
    }
}

pub(crate) const SEALED_RIGHTS: Rights = Rights::DUPLICATE
    .union(Rights::TRANSFER)
    .union(Rights::READ)
    .union(Rights::MAP);

// The quota an execute seal is charged to, and the world that keeps it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Payer<'quota> {
    pub(crate) world: NodeRef,
    pub(crate) quota: &'quota CodeQuota,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum SealRefusal {
    State(StateRefusal),
    NoQuota,
}

#[derive(Debug)]
enum FramePages {
    Mutable(SpinLock<rank::Object, Pages<Block>>),
    Sealed(Pages<Block>),
    Borrowed(Source),
    Cow(SpinLock<rank::Object, CowPages>),
}

#[derive(Debug)]
enum CowPages {
    Shared(DeferredPages),
    Promoting,
    Owned(Pages<Block>),
}

#[derive(Debug)]
struct DeferredPages {
    source: Source,
    spare: Pages<Block>,
}

pub(crate) struct CowPromotion<'object> {
    seat: &'object SpinLock<rank::Object, CowPages>,
    count: u32,
    backing: Option<DeferredPages>,
}

impl CowPromotion<'_> {
    fn copy_pages(&mut self) -> bool {
        let count = self.count;
        let DeferredPages { source, spare } = self
            .backing
            .as_mut()
            .unwrap_or_else(|| panic!("a settled promotion has no backing"));
        source.reach().frames.read(None, |blocks| {
            (0..count).all(|page| {
                let Some(Frame::Writable(target)) = slot_mut(spare, page) else {
                    panic!("a deferred copy lost its prepaid page");
                };
                frame_at(blocks, page).copy_to(target)
            })
        })
    }

    pub(crate) fn with_frames<R>(
        &self,
        page: u32,
        inspect: impl FnOnce(&SealedFrame, &ArenaFrame) -> R,
    ) -> R {
        let DeferredPages { source, spare } = self
            .backing
            .as_ref()
            .unwrap_or_else(|| panic!("a settled promotion has no backing"));
        source.reach().frames.read(None, |blocks| {
            let Frame::Sealed(old) = frame_at(blocks, page) else {
                panic!("a deferred copy source was not sealed");
            };
            let Frame::Writable(new) = frame_at(spare, page) else {
                panic!("a deferred copy lost its prepaid page");
            };
            inspect(old, new)
        })
    }

    fn take_backing(&mut self) -> DeferredPages {
        self.backing
            .take()
            .unwrap_or_else(|| panic!("a promotion was settled twice"))
    }

    fn settle(&self, pages: CowPages) {
        let mut seat = self.seat.lock_leaf();
        assert!(
            matches!(&*seat, CowPages::Promoting),
            "a promotion's frame seat was occupied"
        );
        *seat = pages;
    }

    fn abort(mut self) {
        let backing = self.take_backing();
        self.settle(CowPages::Shared(backing));
    }

    fn complete(mut self) {
        let DeferredPages { source, spare } = self.take_backing();
        self.settle(CowPages::Owned(spare));
        drop(source);
    }
}

impl Drop for CowPromotion<'_> {
    fn drop(&mut self) {
        assert!(
            self.backing.is_none(),
            "a promotion left its frame seat unsettled"
        );
    }
}

fn visit_cow_aliases(
    context: &mut ThreadContext,
    world: &World,
    permit: &MappingPermit<'_>,
    memory: Local<MemoryObject>,
    promotion: &CowPromotion<'_>,
    step: CowStep,
    flush: &mut Flush,
) -> Result<(), u32> {
    let mut last = None;
    while let Some(key) = world.processes.after(last) {
        last = Some(key);
        if let Some(process) = world.processes.hold(key) {
            let visited = process.with_space(context, permit, |_, space| {
                space.cow_aliases(memory, promotion, step, flush)
            });
            match visited {
                Some(result) => result.map_err(|_| status::BUSY)?,
                None if process.space_is_out() => return Err(status::BUSY),
                None => {}
            }
        }
    }
    let mut last = None;
    while let Some(key) = world.staged.after(last) {
        last = Some(key);
        if let Some(staged) = world.staged.hold(key) {
            match staged.with_space(context, permit, |_, space| {
                space.cow_aliases(memory, promotion, step, flush)
            }) {
                Ok(result) => result.map_err(|_| status::BUSY)?,
                Err(Absent::Gone) => {}
                Err(Absent::Busy) => return Err(status::BUSY),
            }
        }
    }
    Ok(())
}

pub(crate) fn promote_cow(
    context: &mut ThreadContext,
    world: &World,
    permit: &MappingPermit<'_>,
    memory: Local<MemoryObject>,
) -> Result<bool, u32> {
    assert!(
        permit.belongs_to(world.node()) && permit.is_exclusive(),
        "a deferred copy promoted without exclusive mapping admission"
    );
    let object = world.memories.hold(memory).ok_or(status::DEAD)?;
    let Some(mut promotion) = object.begin_promotion() else {
        return Ok(false);
    };
    if !promotion.copy_pages() {
        promotion.abort();
        return Err(status::BUSY);
    }
    let mut flush = Flush::none();
    if let Err(reason) = visit_cow_aliases(
        context,
        world,
        permit,
        memory,
        &promotion,
        CowStep::CheckSource,
        &mut flush,
    ) {
        promotion.abort();
        return Err(reason);
    }
    visit_cow_aliases(
        context,
        world,
        permit,
        memory,
        &promotion,
        CowStep::Replace,
        &mut flush,
    )
    .unwrap_or_else(|_| panic!("a preflighted deferred copy refused source replacement"));
    flush.wait(context);
    let mut flush = Flush::none();
    visit_cow_aliases(
        context,
        world,
        permit,
        memory,
        &promotion,
        CowStep::CheckOwned,
        &mut flush,
    )
    .unwrap_or_else(|_| panic!("a replaced deferred copy lost a destination alias"));
    visit_cow_aliases(
        context,
        world,
        permit,
        memory,
        &promotion,
        CowStep::Promote,
        &mut flush,
    )
    .unwrap_or_else(|_| panic!("a preflighted deferred copy refused writable promotion"));
    flush.wait(context);
    promotion.complete();
    Ok(true)
}

impl FramePages {
    fn get_mut(&mut self) -> &mut Pages<Block> {
        match self {
            Self::Mutable(lock) => lock.get_mut(),
            Self::Sealed(blocks) => blocks,
            Self::Borrowed(_) | Self::Cow(_) => {
                panic!("a borrowed or inherited object has no directly mutable frames")
            }
        }
    }

    fn read<R>(
        &self,
        context: Option<&mut ThreadContext>,
        inspect: impl FnOnce(&Pages<Block>) -> R,
    ) -> R {
        match self {
            Self::Borrowed(source) => source.reach().frames.read(context, inspect),
            Self::Sealed(blocks) => inspect(blocks),
            Self::Mutable(lock) => match context {
                Some(context) => inspect(&lock.lock(context)),
                None => inspect(&lock.lock_leaf()),
            },
            Self::Cow(lock) => {
                let mut context = context;
                let source = {
                    let state = match context.as_deref_mut() {
                        Some(context) => lock.lock(context),
                        None => lock.lock_ranked(),
                    };
                    match &*state {
                        CowPages::Shared(backing) => backing.source.reach(),
                        CowPages::Owned(blocks) => return inspect(blocks),
                        CowPages::Promoting => {
                            panic!("a promoting object was read without its world permit")
                        }
                    }
                };
                source.frames.read(context, inspect)
            }
        }
    }

    fn edit_owned<R>(
        &self,
        context: Option<&mut ThreadContext>,
        edit: impl FnOnce(&mut Pages<Block>) -> R,
    ) -> Option<R> {
        match self {
            Self::Mutable(lock) => Some(match context {
                Some(context) => edit(&mut lock.lock(context)),
                None => edit(&mut lock.lock_leaf()),
            }),
            Self::Cow(lock) => {
                let mut state = match context {
                    Some(context) => lock.lock(context),
                    None => lock.lock_leaf(),
                };
                match &mut *state {
                    CowPages::Owned(blocks) => Some(edit(blocks)),
                    CowPages::Shared(_) => None,
                    CowPages::Promoting => {
                        panic!("a promoting object was edited without its world permit")
                    }
                }
            }
            Self::Sealed(_) | Self::Borrowed(_) => None,
        }
    }

    fn is_shared_cow(&self) -> bool {
        match self {
            Self::Cow(lock) => match &*lock.lock_leaf() {
                CowPages::Shared(_) => true,
                CowPages::Owned(_) => false,
                CowPages::Promoting => {
                    panic!("a promoting object was inspected without its world permit")
                }
            },
            _ => false,
        }
    }
}

// Pages of arena data frames, writable until a seal turns every one sealed at once.
#[derive(Debug)]
pub(crate) struct MemoryObject {
    state: AtomicU64,
    sealed_colours: AtomicU64,
    kind: Kind,
    pages: u32,
    frames: FramePages,
    charged: SpinLock<Leaf, Option<NodeRef>>,
    mappers: SpinLock<Leaf, Mappers>,
}

impl MemoryObject {
    // The block pages, one data frame per page and the mapper slots' page; `None` when no arena
    // could hold them.
    pub(crate) fn frames_for(pages: u32, mappers: u32) -> Option<u32> {
        let blocks = pages.div_ceil(PER_BLOCK);
        if blocks > object_pool::PAGES || mappers > MAPPERS {
            return None;
        }
        Pages::<Block>::frames_for(blocks)
            .checked_add(pages)?
            .checked_add(Pages::<MapperBlock>::frames_for(u32::from(mappers > 0)))
    }

    pub(crate) fn new(earmark: &mut Earmark, kind: Kind, pages: u32, mappers: u32) -> Self {
        let mut blocks = Pages::build(earmark, pages.div_ceil(PER_BLOCK));
        for page in 0..pages {
            let Some(frame) = earmark.take(FrameKind::ArenaData) else {
                panic!("a memory object outran the earmark its pages were counted for");
            };
            *slot_mut(&mut blocks, page) = Some(Frame::Writable(frame));
        }
        Self {
            state: AtomicU64::new(StateWord::WRITABLE.bits()),
            sealed_colours: AtomicU64::new(0),
            kind,
            pages,
            frames: FramePages::Mutable(SpinLock::new(blocks)),
            charged: SpinLock::new(None),
            mappers: SpinLock::new(Mappers::new(
                mappers,
                Pages::build(earmark, u32::from(mappers > 0)),
            )),
        }
    }

    pub(crate) fn into_backing(mut self) -> Self {
        if *self.sealed_colours.get_mut() != 0 {
            let blocks = core::mem::replace(self.frames.get_mut(), Pages::EMPTY);
            self.frames = FramePages::Sealed(blocks);
        }
        self
    }

    pub(crate) fn within(&self, colours: ColourMask) -> bool {
        pool::colour_mask(self.sealed_colours.load(Ordering::Acquire))
            .is_some_and(|mask| mask.is_within(colours))
    }

    pub(crate) fn inherit_executable(
        from: &World,
        to: &World,
        memory: Local<Self>,
        (payer, debited): (NodeRef, u32),
    ) -> Option<Self> {
        if from.node() == to.node() || !to.scheduler_path().contains(from.node()) {
            return None;
        }
        let source = from.memories.hold(memory)?;
        if source.charged() != Some(payer) || source.kind != Kind::Sealable {
            return None;
        }
        let state = StateWord::from_bits(source.state.load(Ordering::Acquire))?
            .inherit_executable(source.pages, debited, source.within(to.colours()))?;
        Some(source.borrow(Source::acquire(from, memory)?, state, Some(payer)))
    }

    // A read-only object of `to` over the frames `from` keeps sealed.
    pub(crate) fn inherit_sealed(from: &World, to: &World, memory: Local<Self>) -> Option<Self> {
        if from.node() == to.node() || !to.scheduler_path().contains(from.node()) {
            return None;
        }
        let source = from.memories.hold(memory)?;
        let state = StateWord::from_bits(source.state.load(Ordering::Acquire))?;
        if source.kind != Kind::Sealable
            || state.state() != ObjectState::SealedRead
            || !source.within(to.colours())
        {
            return None;
        }
        Some(source.borrow(Source::acquire(from, memory)?, state, None))
    }

    fn borrow(&self, source: Source, state: StateWord, charged: Option<NodeRef>) -> Self {
        Self {
            state: AtomicU64::new(state.bits()),
            sealed_colours: AtomicU64::new(0),
            kind: self.kind,
            pages: self.pages,
            frames: FramePages::Borrowed(source),
            charged: SpinLock::new(charged),
            mappers: SpinLock::new(Mappers::new(0, Pages::EMPTY)),
        }
    }

    // The object of `owner` whose frames this read-only object borrows.
    pub(crate) fn borrowed_from(&self, owner: NodeRef) -> Option<Local<Self>> {
        match &self.frames {
            FramePages::Borrowed(Source(source))
                if source.world == owner && self.state() == ObjectState::SealedRead =>
            {
                Some(source.memory)
            }
            _ => None,
        }
    }

    pub(crate) fn writable_page(&mut self, page: u32) -> &mut ArenaFrame {
        let Some(Frame::Writable(frame)) = slot_mut(self.frames.get_mut(), page) else {
            panic!("a new object has no writable destination frame");
        };
        frame
    }

    pub(crate) fn copy_into(&self, earmark: &mut Earmark) -> Self {
        let mut copy = Self::new(earmark, self.kind, self.pages, 0);
        for page in 0..self.pages {
            let target = copy.writable_page(page);
            self.frames.read(None, |blocks| {
                assert!(
                    frame_at(blocks, page).copy_to(target),
                    "a whole frame copy was refused"
                );
            });
        }
        copy
    }

    pub(crate) fn copy_deferred(
        owner: &World,
        memory: Local<Self>,
        earmark: &mut Earmark,
    ) -> Option<Self> {
        let source = Source::acquire(owner, memory)?;
        let original = source.reach();
        if original.kind != Kind::Sealable || original.state() != ObjectState::SealedRead {
            return None;
        }
        let mut copy = Self::new(earmark, Kind::Sealable, original.pages, 0);
        let spare = core::mem::replace(copy.frames.get_mut(), Pages::EMPTY);
        let backing = DeferredPages { source, spare };
        copy.frames = FramePages::Cow(SpinLock::new(CowPages::Shared(backing)));
        Some(copy)
    }

    pub(crate) fn has_deferred_copy(&self) -> bool {
        self.frames.is_shared_cow()
    }

    pub(crate) fn can_seal(&self, seal: Seal) -> Result<(), StateRefusal> {
        StateWord::from_bits(self.state.load(Ordering::Acquire))
            .ok_or(StateRefusal::Sealed)?
            .seal(seal)
            .map(|_| ())
    }

    fn begin_promotion(&self) -> Option<CowPromotion<'_>> {
        let FramePages::Cow(seat) = &self.frames else {
            return None;
        };
        let mut state = seat.lock_leaf();
        if matches!(&*state, CowPages::Owned(_)) {
            return None;
        }
        let CowPages::Shared(backing) = core::mem::replace(&mut *state, CowPages::Promoting) else {
            panic!("a deferred copy was promoted twice without its world permit");
        };
        Some(CowPromotion {
            seat,
            count: self.pages,
            backing: Some(backing),
        })
    }

    pub(crate) fn mapping_access(
        &self,
        requested: wost::arch::current::paging::UserAccess,
    ) -> wost::arch::current::paging::UserAccess {
        if self.has_deferred_copy() {
            wost::arch::current::paging::UserAccess::Read
        } else {
            requested
        }
    }

    pub(crate) fn dma_frames_for(pages: u32, mappers: u32, control: bool) -> Option<u32> {
        Self::frames_for(pages, mappers)?
            .checked_add(Segments::frames_for(pages)?)?
            .checked_add(pages)?
            .checked_add(if control { 4 } else { 0 })
    }

    pub(crate) fn new_dma(earmark: &mut Earmark, pages: u32, mappers: u32, control: bool) -> Self {
        let mut segments = Segments::new(earmark, pages as usize);
        let mut object = Self::new(earmark, Kind::Shareable, pages, mappers);
        for page in 0..pages {
            let slot = slot_mut(object.frames.get_mut(), page);
            let Some(Frame::Writable(frame)) = slot.take() else {
                panic!("a new DMA object lost its writable data page");
            };
            let (bytes, segment) = dma_page(earmark, frame);
            *slot = Some(Frame::Dma(bytes));
            segments.init(page as usize, segment);
        }
        if control {
            segments.init_control(core::array::from_fn(|_| {
                let frame = earmark
                    .take(FrameKind::ArenaData)
                    .unwrap_or_else(|| panic!("a DMA control page outran its earmark"));
                let (_, segment) = dma_page(earmark, frame);
                segment
            }));
        }
        object.mappers.get_mut().access = Access::dma(segments);
        object
    }

    pub(crate) const fn kind(&self) -> Kind {
        self.kind
    }

    pub(crate) fn state(&self) -> ObjectState {
        match StateWord::from_bits(self.state.load(Ordering::Acquire)) {
            Some(word) => word.state(),
            None => panic!("a memory object's state word is not a state"),
        }
    }

    pub(crate) const fn pages(&self) -> u32 {
        self.pages
    }

    pub(crate) fn foreign_capacity(&self) -> u32 {
        self.mappers.lock_leaf().count
    }

    // The world whose code quota an execute seal charged.
    pub(crate) fn charged(&self) -> Option<NodeRef> {
        *self.charged.lock_leaf()
    }

    pub(crate) fn bytes(&self) -> u64 {
        u64::from(self.pages) * PAGE_SIZE
    }

    pub(crate) fn initializer<R>(
        &self,
        context: &mut ThreadContext,
        use_frame: impl FnOnce(&SealedFrame) -> R,
    ) -> Option<R> {
        if self.kind != Kind::Sealable || self.pages != 1 || self.state() != ObjectState::SealedRead
        {
            return None;
        }
        self.frames
            .read(Some(context), |blocks| match frame_at(blocks, 0) {
                Frame::Sealed(frame) => Some(use_frame(frame)),
                _ => None,
            })
    }

    fn transition(
        &self,
        next: impl Fn(StateWord) -> Result<StateWord, StateRefusal>,
    ) -> Result<(), StateRefusal> {
        let mut seen = self.state.load(Ordering::Acquire);
        loop {
            let Some(word) = StateWord::from_bits(seen) else {
                panic!("a memory object's state word {seen:#x} is not a state");
            };
            let wanted = next(word)?.bits();
            match self.state.compare_exchange_weak(
                seen,
                wanted,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(current) => seen = current,
            }
        }
    }

    pub(crate) fn acquire_writer(&self) -> Result<(), StateRefusal> {
        self.transition(StateWord::acquire_writer)
    }

    pub(crate) fn release_writer(&self) {
        if let Err(refusal) = self.transition(StateWord::release_writer) {
            panic!("a memory object's writer was released twice: {refusal}");
        }
    }

    // `false` when the range runs past the object.
    pub(crate) fn read(&self, at: u64, into: &mut [u8]) -> bool {
        if !self.covers(at, into.len()) {
            return false;
        }
        self.frames.read(None, |blocks| {
            let mut done = 0;
            while done < into.len() {
                let (page, offset, len) = span(at, done, into.len());
                let chunk = &mut into[done..done + len];
                let read = frame_at(blocks, page).read_at(offset, chunk);
                assert!(read, "a covered page of a memory object refused a read");
                done += len;
            }
        });
        true
    }

    // The caller holds a writer, so no seal can turn a frame sealed under it. A leaf guard, so a
    // reply copies into a caller's registered buffer under a pin of the caller's world.
    pub(crate) fn write(&self, at: u64, bytes: &[u8]) -> bool {
        if !self.covers(at, bytes.len()) {
            return false;
        }
        self.frames
            .edit_owned(None, |blocks| {
                let mut done = 0;
                while done < bytes.len() {
                    let (page, offset, len) = span(at, done, bytes.len());
                    let chunk = &bytes[done..done + len];
                    let written = match slot_mut(blocks, page) {
                        Some(Frame::Writable(frame)) => frame.write_at(offset, chunk),
                        Some(Frame::Dma(frame)) => frame.write_at(offset, chunk),
                        _ => false,
                    };
                    assert!(
                        written,
                        "a covered writable page of a memory object refused a write"
                    );
                    done += len;
                }
            })
            .is_some()
    }

    fn covers(&self, at: u64, len: usize) -> bool {
        at.checked_add(len as u64)
            .is_some_and(|end| end <= self.bytes())
    }

    // Only from writable with no writer; an execute seal is charged before the state moves and
    // credited back on a refusal. Every frame is sealed and flushed before this returns.
    pub(crate) fn seal(
        &self,
        context: &mut ThreadContext,
        seal: Seal,
        payer: Option<Payer<'_>>,
    ) -> Result<(), SealRefusal> {
        let payer = match (seal, payer) {
            (Seal::Execute, None) => return Err(SealRefusal::NoQuota),
            (Seal::Execute, Some(payer)) => Some(payer),
            (Seal::Read, _) => None,
        };
        if let Some(payer) = payer
            && payer.quota.debit(self.pages).is_err()
        {
            return Err(SealRefusal::NoQuota);
        }
        if let Err(refusal) = self.seal_charged(context, payer.map(|payer| payer.world)) {
            if let Some(payer) = payer {
                payer.quota.credit(self.pages);
            }
            return Err(SealRefusal::State(refusal));
        }
        Ok(())
    }

    // `charged` already carries the pages; the state moves under its lock, so a seal is seen charged.
    pub(crate) fn seal_charged(
        &self,
        context: &mut ThreadContext,
        charged: Option<NodeRef>,
    ) -> Result<(), StateRefusal> {
        if self.frames.is_shared_cow() {
            return Err(StateRefusal::Busy);
        }
        let seal = if charged.is_some() {
            Seal::Execute
        } else {
            Seal::Read
        };
        {
            let mut slot = self.charged.lock_leaf();
            self.transition(|word| word.seal(seal))?;
            *slot = charged;
        }
        let mut flush = Flush::none();
        self.frames
            .edit_owned(Some(context), |blocks| {
                for start in (0..self.pages).step_by(pool::SEAL_BATCH) {
                    let frames = core::array::from_fn(|i| {
                        let page = start + i as u32;
                        if page >= self.pages {
                            return None;
                        }
                        let Some(Frame::Writable(frame)) = slot_mut(blocks, page).take() else {
                            panic!("a memory object sealed a page that was not writable");
                        };
                        Some(frame)
                    });
                    let sealed = ArenaFrame::seal_batch(frames, &mut flush);
                    for (i, frame) in sealed.into_iter().enumerate() {
                        if let Some(frame) = frame {
                            *slot_mut(blocks, start + i as u32) = Some(Frame::Sealing(frame));
                        }
                    }
                }
            })
            .unwrap_or_else(|| panic!("a sealed frame collection accepted another seal"));
        flush.wait(context);
        let colours = u64::from(pool::colours());
        let mut bits = 0;
        self.frames
            .edit_owned(Some(context), |blocks| {
                for page in 0..self.pages {
                    let slot = slot_mut(blocks, page);
                    let Some(Frame::Sealing(sealing)) = slot.take() else {
                        panic!("a memory object's sealing page changed under its seal");
                    };
                    let Ok(frame) = sealing.finish() else {
                        panic!("a memory object's page awaited its flush and is still not sealed");
                    };
                    bits |= 1u64 << (frame.address().get() / PAGE_SIZE % colours);
                    *slot = Some(Frame::Sealed(frame));
                }
            })
            .unwrap_or_else(|| panic!("a sealed frame collection accepted another seal"));
        self.sealed_colours.store(bits, Ordering::Release);
        Ok(())
    }

    pub(crate) fn frames<E>(
        &self,
        context: &mut ThreadContext,
        first: u32,
        pages: u64,
        mut visit: impl FnMut(u64, FrameRef<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        self.frames.read(Some(context), |blocks| {
            for index in 0..pages {
                let Some(page) = u32::try_from(index)
                    .ok()
                    .and_then(|index| first.checked_add(index))
                    .filter(|page| *page < self.pages)
                else {
                    panic!("a mapping record ran past its object");
                };
                let frame = match frame_at(blocks, page) {
                    Frame::Writable(frame) => FrameRef::Writable(frame),
                    Frame::Dma(frame) => frame.frame_ref(),
                    Frame::Sealed(frame) => FrameRef::Sealed(frame),
                    Frame::Sealing(frame) => FrameRef::Sealing(frame),
                };
                visit(index, frame)?;
            }
            Ok(())
        })
    }
}

#[derive(Debug)]
pub(crate) struct DmaLoan {
    world: Hold<World>,
    local: Local<MemoryObject>,
    segments: Option<Segments>,
}

impl DmaLoan {
    pub(crate) fn take(
        owner: NodeRef,
        target: NodeRef,
        local: Local<MemoryObject>,
    ) -> Result<Self, u32> {
        let world = registry::hold(owner).ok_or(status::DEAD)?;
        world
            .memories
            .acquire(local)
            .map_err(|_| status::BAD_HANDLE)?;
        let segments = world
            .memories
            .hold(local)
            .ok_or(status::BAD_HANDLE)
            .and_then(|object| object.lend_dma(target));
        let segments = match segments {
            Ok(segments) => segments,
            Err(code) => {
                release(&world, local);
                return Err(code);
            }
        };
        Ok(Self {
            world,
            local,
            segments: Some(segments),
        })
    }

    pub(crate) fn segments(&mut self) -> &mut [DmaSegment] {
        self.backing().contiguous()
    }

    pub(crate) fn backing(&mut self) -> &mut Segments {
        self.segments
            .as_mut()
            .unwrap_or_else(|| panic!("a live DMA loan lost its backing"))
    }

    pub(crate) fn admit(&self) {
        let Some(object) = self.world.memories.hold(self.local) else {
            panic!("a DMA loan lost its memory object");
        };
        assert!(
            object.mappers.lock_leaf().access.admit(),
            "an unprepared DMA loan was admitted"
        );
    }
}

impl Drop for DmaLoan {
    fn drop(&mut self) {
        let mut segments = self
            .segments
            .take()
            .unwrap_or_else(|| panic!("a DMA loan was returned twice"));
        if let Some(object) = self.world.memories.hold(self.local) {
            let drained = segments.reusable().then_some(segments);
            assert!(
                object.mappers.lock_leaf().access.retire(drained),
                "DMA pages returned twice"
            );
        }
        release(&self.world, self.local);
    }
}

impl MemoryObject {
    fn lend_dma(&self, target: NodeRef) -> Result<Segments, u32> {
        let mut mappers = self.mappers.lock_leaf();
        if mappers.closed {
            return Err(status::DEAD);
        }
        let (access, slots) = mappers.parts();
        access
            .prepare(target, slots)
            .map_err(|refusal| match refusal {
                PrepareRefusal::Busy => status::BUSY,
                PrepareRefusal::Retained => status::IO,
                PrepareRefusal::NotDma => status::BAD_HANDLE,
            })
    }

    // Free to Reserved for a mapping `process` makes.
    pub(crate) fn claim(&self, process: ProcessRef) -> Result<Claim, ClaimRefusal> {
        let mut mappers = self.mappers.lock_leaf();
        if mappers.closed {
            return Err(ClaimRefusal::Closed);
        }
        let (access, slots) = mappers.parts();
        let (index, generation) =
            access
                .claim(process.world(), process, slots)
                .map_err(|refusal| match refusal {
                    dma_loan::ClaimRefusal::Denied => ClaimRefusal::Denied,
                    dma_loan::ClaimRefusal::Full => ClaimRefusal::Full,
                })?;
        Ok(Claim {
            slot: index as u16,
            generation,
        })
    }

    // `false` when the owner revoked the slot meanwhile; the mapper then takes its mapping down.
    pub(crate) fn commit(&self, claim: Claim) -> bool {
        let mut mappers = self.mappers.lock_leaf();
        let mapper = mappers.mapper(usize::from(claim.slot));
        match mapper.slot.next(MapperEvent::Commit(claim.generation)) {
            Ok(slot) => {
                mapper.slot = slot;
                true
            }
            Err(MapperRefusal::Revoking) => false,
            Err(refusal) => panic!("a reserved mapper slot left its mapper: {refusal}"),
        }
    }

    // The mapping is gone and flushed, so a slot its owner is revoking goes back to it as well.
    pub(crate) fn vacate(&self, claim: Claim) {
        let mut mappers = self.mappers.lock_leaf();
        let mapper = mappers.mapper(usize::from(claim.slot));
        let event = match mapper.slot.state() {
            MapperState::Reserved => MapperEvent::Abort(claim.generation),
            MapperState::Revoking => MapperEvent::Finish(claim.generation),
            _ => MapperEvent::Unmap(claim.generation),
        };
        if let Ok(slot) = mapper.slot.next(event) {
            mapper.slot = slot;
        }
    }

    // No slot is claimed after this; `true` when no other world maps the object.
    fn close(&self) -> bool {
        let mut mappers = self.mappers.lock_leaf();
        mappers.closed = true;
        dma_loan::idle(mappers.parts().1)
    }

    pub(crate) fn revoking(&self, claim: Claim) -> bool {
        let mut mappers = self.mappers.lock_leaf();
        let slot = mappers.mapper(usize::from(claim.slot)).slot;
        slot.state() == MapperState::Revoking && slot.generation() == claim.generation
    }

    // A revoking slot whose mapping is gone and flushed is free again; a repeat changes nothing.
    pub(crate) fn finish(&self, claim: Claim) {
        let mut mappers = self.mappers.lock_leaf();
        let mapper = mappers.mapper(usize::from(claim.slot));
        if let Ok(slot) = mapper.slot.next(MapperEvent::Finish(claim.generation)) {
            mapper.slot = slot;
        }
    }

    // Takes every mapping of this object out of the other worlds' spaces and frees its slot;
    // `false` while one waits for the operation that has its space out, for the reaper to retry.
    pub(crate) fn revoke(&self, context: &mut ThreadContext) -> bool {
        let count = {
            let mut mappers = self.mappers.lock_leaf();
            mappers.closed = true;
            let (_, slots) = mappers.parts();
            for mapper in &mut *slots {
                let revoke = MapperEvent::Revoke(mapper.slot.generation());
                if let Ok(slot) = mapper.slot.next(revoke) {
                    mapper.slot = slot;
                }
            }
            slots.len()
        };
        for index in 0..count {
            let process = {
                let mut mappers = self.mappers.lock_leaf();
                let mapper = mappers.mapper(index);
                if mapper.slot.state() != MapperState::Revoking {
                    continue;
                }
                let Some(process) = mapper.process else {
                    panic!("a mapper slot was claimed for no space");
                };
                process
            };
            if let Some((_, mapper)) = process.hold() {
                mapper.revoke(context);
            }
        }
        dma_loan::idle(self.mappers.lock_leaf().parts().1)
    }
}

fn dma_page(earmark: &mut Earmark, frame: ArenaFrame) -> (SharedBytes, DmaSegment) {
    let home = earmark
        .take(FrameKind::ArenaObject)
        .unwrap_or_else(|| panic!("a new DMA page outran the earmark for its home"));
    frame
        .share(home)
        .into_dma()
        .unwrap_or_else(|| panic!("a DMA page was no data frame"))
}

// Outside any pin or lock. The last reference ends the object here unless another world maps it
// or holds it for a moment; the reaper ends it then.
pub(crate) fn release(world: &World, memory: Local<MemoryObject>) {
    if let Ok(Released::NowZero) = world.memories.release(memory) {
        let unmapped = world
            .memories
            .hold(memory)
            .is_some_and(|object| object.close());
        if !(unmapped && remove(world, memory)) {
            condemn(world, memory);
        }
    }
}

// The writer and the strong reference an operation pinned the object with.
pub(crate) fn unpin(world: &World, memory: Local<MemoryObject>) {
    if let Some(object) = world.memories.hold(memory) {
        object.release_writer();
    }
    release(world, memory);
}

// Under a pin of the object's world, so a last release leaves the end to the reaper; `false` once
// no reference remains.
pub(crate) fn release_pinned(world: &World, memory: Local<MemoryObject>) -> bool {
    match world.memories.release(memory) {
        Ok(Released::Held) => true,
        Ok(Released::NowZero) => {
            condemn(world, memory);
            false
        }
        Err(_) => false,
    }
}

// Only a shareable object enters another world.
pub(crate) fn shareable(world: NodeRef, memory: Local<MemoryObject>) -> bool {
    registry::hold(world)
        .and_then(|world| world.memories.hold(memory))
        .is_some_and(|object| object.kind() == Kind::Shareable)
}

// An object moved out of `origin` arrives as a weak name and the sender's count goes; it arrives
// dead when that count was the last or `origin` is no longer live.
pub(crate) fn arrive(origin: NodeRef, memory: Local<MemoryObject>) -> ObjectRef {
    match registry::pin(origin, Admission::Live) {
        Some(world) if release_pinned(&world, memory) => ObjectRef::ForeignMemory(Foreign {
            world: origin,
            memory,
        }),
        _ => ObjectRef::Dead(ObjectType::Memory),
    }
}

// `false` while a hold still borrows the object.
fn remove(world: &World, memory: Local<MemoryObject>) -> bool {
    !matches!(world.memories.remove(memory), Err(Removal::Borrowed))
}

// Only one collection per world waits in the reaper's ring, however often objects are condemned.
fn condemn(world: &World, memory: Local<MemoryObject>) {
    doom(world, memory);
    if !world.memories_queued.swap(true, Ordering::AcqRel) {
        crate::reaper::submit_memories(world.node());
    }
}

fn doom(world: &World, memory: Local<MemoryObject>) {
    let Some(object) = world.memories.hold(memory) else {
        panic!("a memory object went before the reaper ended it");
    };
    let mut head = world.doomed_memories.load(Ordering::Acquire);
    loop {
        object.mappers.lock_leaf().doomed = (head != NO_OBJECT).then(|| Local::from_bits(head));
        match world.doomed_memories.compare_exchange(
            head,
            memory.to_bits(),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(now) => head = now,
        }
    }
}

// The reaper's step for a world's objects whose last reference went while another world mapped
// or held them.
pub(crate) fn collect(context: &mut ThreadContext, node: NodeRef) {
    if let Some(world) = registry::hold(node) {
        world.memories_queued.swap(false, Ordering::AcqRel);
        end_doomed(context, &world, condemn);
    }
}

// An object not yet ended goes back on the chain through `again`.
fn end_doomed(context: &mut ThreadContext, world: &World, again: fn(&World, Local<MemoryObject>)) {
    let first = world.doomed_memories.swap(NO_OBJECT, Ordering::AcqRel);
    let mut next = (first != NO_OBJECT).then(|| Local::from_bits(first));
    while let Some(memory) = next {
        let Some(object) = world.memories.hold(memory) else {
            panic!("a condemned memory object went before the reaper ended it");
        };
        next = object.mappers.lock_leaf().doomed.take();
        let revoked = object.revoke(context);
        drop(object);
        if !(revoked && remove(world, memory)) {
            again(world, memory);
        }
    }
}

// A dying world takes its objects out of every other world's space before its processes close
// their handles, so no mapping elsewhere outlives the moment its endpoints close.
pub(crate) fn revoke_all(context: &mut ThreadContext, world: &World) -> Progress {
    let mut revoked = true;
    let mut last = None;
    while let Some(memory) = world.memories.after(last) {
        last = Some(memory);
        if let Some(object) = world.memories.hold(memory) {
            revoked &= object.revoke(context);
        }
    }
    if revoked {
        Progress::Done
    } else {
        Progress::Pending
    }
}

// Once no other world can take a reference, a dying world's objects all end, those still in
// transit included; nobody releases their counts in inboxes after this. The world step retries
// what is left, so nothing here asks the reaper again.
pub(crate) fn end_all(context: &mut ThreadContext, world: &World) -> Progress {
    end_doomed(context, world, doom);
    let mut last = None;
    while let Some(memory) = world.memories.after(last) {
        last = Some(memory);
        while let Ok(released) = world.memories.release(memory) {
            if let Released::NowZero = released {
                doom(world, memory);
                break;
            }
        }
    }
    end_doomed(context, world, doom);
    if world.memories.is_empty() {
        Progress::Done
    } else {
        Progress::Pending
    }
}

// Some object of the world is mapped in another world's space through a committed slot.
#[cfg(feature = "selftest")]
pub(crate) fn mapped_abroad(node: NodeRef) -> bool {
    let Some(world) = registry::hold(node) else {
        return false;
    };
    let mut last = None;
    while let Some(memory) = world.memories.after(last) {
        last = Some(memory);
        let occupied = world.memories.hold(memory).is_some_and(|object| {
            let mut mappers = object.mappers.lock_leaf();
            let (_, slots) = mappers.parts();
            slots
                .iter()
                .any(|mapper| mapper.slot.state() == MapperState::Occupied)
        });
        if occupied {
            return true;
        }
    }
    false
}

// The frames go back to the arena here; a dropped object page would forget them.
impl Drop for MemoryObject {
    fn drop(&mut self) {
        let blocks = match &mut self.frames {
            FramePages::Mutable(lock) => Some(lock.get_mut()),
            FramePages::Sealed(blocks) => Some(blocks),
            FramePages::Borrowed(_) => None,
            FramePages::Cow(lock) => match lock.get_mut() {
                CowPages::Shared(backing) => Some(&mut backing.spare),
                CowPages::Owned(blocks) => Some(blocks),
                CowPages::Promoting => panic!("a deferred copy was dropped during promotion"),
            },
        };
        if let Some(blocks) = blocks {
            for page in 0..self.pages {
                drop(slot_mut(blocks, page).take());
            }
        }
        if let Some(world) = self.charged.get_mut().take()
            && let Some(world) = registry::hold(world)
        {
            world.code.credit(self.pages);
        }
    }
}

fn frame_at(blocks: &Pages<Block>, page: u32) -> &Frame {
    blocks
        .get(page / PER_BLOCK)
        .and_then(|block| block.frames.get((page % PER_BLOCK) as usize))
        .and_then(Option::as_ref)
        .unwrap_or_else(|| panic!("a live object lost frame {page}"))
}

fn slot_mut(blocks: &mut Pages<Block>, page: u32) -> &mut Option<Frame> {
    let Some(slot) = blocks
        .get_mut(page / PER_BLOCK)
        .and_then(|block| block.frames.get_mut((page % PER_BLOCK) as usize))
    else {
        panic!("a memory object lost the block of page {page}");
    };
    slot
}

// The page, offset in it and length of the next run of a copy that has done `done` bytes.
fn span(at: u64, done: usize, total: usize) -> (u32, usize, usize) {
    let position = at + done as u64;
    let offset = (position % PAGE_SIZE) as usize;
    let len = (PAGE_BYTES - offset).min(total - done);
    ((position / PAGE_SIZE) as u32, offset, len)
}
