use core::sync::atomic::{AtomicU64, Ordering};

mod dma;
mod quota;

use core::ops::Deref;

use memory_object::{
    MapperEvent, MapperRefusal, MapperSlot, MapperState, ObjectState, Seal, StateRefusal, StateWord,
};
use native_abi::Rights;
use native_abi::limits::MAPPERS;
use native_abi::ring::status;
use world_tree::{Admission, NodeRef, Progress};
use wost::arch::current::paging::{Flush, FrameRef};
use wost::mm::pool::{ArenaFrame, Earmark, FrameKind, SealedFrame};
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
use crate::thread::ThreadContext;
use crate::world::{World, registry};

const PER_BLOCK: u32 = 64;

const PAGE_BYTES: usize = PAGE_SIZE as usize;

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

#[derive(Clone, Copy, Debug)]
struct Mapper {
    slot: MapperSlot,
    // The process whose space maps the object.
    process: Option<ProcessRef>,
}

#[derive(Debug)]
struct MapperBlock {
    mappers: [Mapper; MAPPERS as usize],
}

impl Blank for MapperBlock {
    const BLANK: Self = Self {
        mappers: [Mapper {
            slot: MapperSlot::FREE,
            process: None,
        }; MAPPERS as usize],
    };
}

// The slots other worlds map the object through, prepaid by its creator.
#[derive(Debug)]
struct Mappers {
    block: Pages<MapperBlock>,
    count: u32,
    dma: Option<DmaPages>,
    // Set once the object or its world is ending: no slot is claimed after.
    closed: bool,
    // The next object on its world's chain for the reaper.
    doomed: Option<Local<MemoryObject>>,
}

impl Mappers {
    fn mapper(&mut self, index: u32) -> &mut Mapper {
        let block = if index < self.count {
            self.block.get_mut(0)
        } else {
            None
        };
        let Some(mapper) = block.and_then(|block| block.mappers.get_mut(index as usize)) else {
            panic!("a memory object lost mapper slot {index}");
        };
        mapper
    }

    fn idle(&mut self) -> bool {
        (0..self.count).all(|index| {
            matches!(
                self.mapper(index).slot.state(),
                MapperState::Free | MapperState::Retired
            )
        })
    }
}

#[derive(Debug)]
enum DmaPages {
    Available(Segments),
    Preparing(NodeRef),
    Loaned(NodeRef),
    Retained,
}

#[derive(Debug)]
enum Frame {
    Writable(ArenaFrame),
    Dma(SharedBytes),
    Sealing(Sealing<SealedFrame>),
    Sealed(SealedFrame),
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

// Pages of arena data frames, writable until a seal turns every one sealed at once.
#[derive(Debug)]
pub(crate) struct MemoryObject {
    state: AtomicU64,
    kind: Kind,
    pages: u32,
    frames: SpinLock<rank::Object, Pages<Block>>,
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
            kind,
            pages,
            frames: SpinLock::new(blocks),
            charged: SpinLock::new(None),
            mappers: SpinLock::new(Mappers {
                block: Pages::build(earmark, u32::from(mappers > 0)),
                count: mappers,
                dma: None,
                closed: false,
                doomed: None,
            }),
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
        object.mappers.get_mut().dma = Some(DmaPages::Available(segments));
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
        let mut frames = self.frames.lock(context);
        match slot_mut(&mut frames, 0) {
            Some(Frame::Sealed(frame)) => Some(use_frame(frame)),
            _ => None,
        }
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
        let mut blocks = self.frames.lock_leaf();
        let mut done = 0;
        while done < into.len() {
            let (page, offset, len) = span(at, done, into.len());
            let chunk = &mut into[done..done + len];
            let read = match slot_mut(&mut blocks, page) {
                Some(Frame::Writable(frame)) => frame.read_at(offset, chunk),
                Some(Frame::Dma(frame)) => frame.read_at(offset, chunk),
                Some(Frame::Sealing(frame)) => frame.sealed().read_at(offset, chunk),
                Some(Frame::Sealed(frame)) => frame.read_at(offset, chunk),
                None => false,
            };
            assert!(read, "a covered page of a memory object refused a read");
            done += len;
        }
        true
    }

    // The caller holds a writer, so no seal can turn a frame sealed under it. A leaf guard, so a
    // reply copies into a caller's registered buffer under a pin of the caller's world.
    pub(crate) fn write(&self, at: u64, bytes: &[u8]) -> bool {
        if !self.covers(at, bytes.len()) {
            return false;
        }
        let mut blocks = self.frames.lock_leaf();
        let mut done = 0;
        while done < bytes.len() {
            let (page, offset, len) = span(at, done, bytes.len());
            let chunk = &bytes[done..done + len];
            let written = match slot_mut(&mut blocks, page) {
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
        true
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
        if let Err(refusal) = self.seal_charged(context, seal, payer.map(|payer| payer.world)) {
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
        seal: Seal,
        charged: Option<NodeRef>,
    ) -> Result<(), StateRefusal> {
        {
            let mut slot = self.charged.lock_leaf();
            self.transition(|word| word.seal(seal))?;
            *slot = charged;
        }
        let mut flush = Flush::none();
        {
            let mut blocks = self.frames.lock(context);
            for page in 0..self.pages {
                let slot = slot_mut(&mut blocks, page);
                let Some(Frame::Writable(frame)) = slot.take() else {
                    panic!("a memory object sealed a page that was not writable");
                };
                *slot = Some(Frame::Sealing(frame.seal(&mut flush)));
            }
        }
        flush.wait(context);
        let mut blocks = self.frames.lock(context);
        for page in 0..self.pages {
            let slot = slot_mut(&mut blocks, page);
            let Some(Frame::Sealing(sealing)) = slot.take() else {
                panic!("a memory object's sealing page changed under its seal");
            };
            let Ok(frame) = sealing.finish() else {
                panic!("a memory object's page awaited its flush and is still not sealed");
            };
            *slot = Some(Frame::Sealed(frame));
        }
        Ok(())
    }

    // Each of `pages` frames from page `first`, under the object's lock, with its index in the run.
    pub(crate) fn frames<E>(
        &self,
        context: &mut ThreadContext,
        first: u32,
        pages: u64,
        mut visit: impl FnMut(u64, FrameRef<'_>) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut blocks = self.frames.lock(context);
        for index in 0..pages {
            let Some(page) = u32::try_from(index)
                .ok()
                .and_then(|index| first.checked_add(index))
                .filter(|page| *page < self.pages)
            else {
                panic!("a mapping record ran past its object");
            };
            let frame = match slot_mut(&mut blocks, page) {
                Some(Frame::Writable(frame)) => FrameRef::Writable(frame),
                Some(Frame::Dma(frame)) => frame.frame_ref(),
                Some(Frame::Sealed(frame)) => FrameRef::Sealed(frame),
                Some(Frame::Sealing(frame)) => FrameRef::Sealed(frame.sealed()),
                None => panic!("a memory object lost page {page}"),
            };
            visit(index, frame)?;
        }
        Ok(())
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
        let mut mappers = object.mappers.lock_leaf();
        let Some(DmaPages::Preparing(target)) = mappers.dma else {
            panic!("an unprepared DMA loan was admitted");
        };
        mappers.dma = Some(DmaPages::Loaned(target));
    }
}

impl Drop for DmaLoan {
    fn drop(&mut self) {
        let mut segments = self
            .segments
            .take()
            .unwrap_or_else(|| panic!("a DMA loan was returned twice"));
        if let Some(object) = self.world.memories.hold(self.local) {
            let returned = if segments.reusable() {
                DmaPages::Available(segments)
            } else {
                drop(segments);
                DmaPages::Retained
            };
            let previous = object.mappers.lock_leaf().dma.replace(returned);
            assert!(
                matches!(previous, Some(DmaPages::Preparing(_) | DmaPages::Loaned(_))),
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
        match mappers.dma {
            Some(DmaPages::Available(_)) => {}
            Some(DmaPages::Preparing(_) | DmaPages::Loaned(_)) => return Err(status::BUSY),
            Some(DmaPages::Retained) => return Err(status::IO),
            None => return Err(status::BAD_HANDLE),
        }
        // The previous target's mapper slots clear only after its translations are gone.
        if !mappers.idle() {
            return Err(status::BUSY);
        }
        let Some(DmaPages::Available(segments)) = mappers.dma.replace(DmaPages::Preparing(target))
        else {
            panic!("the DMA pages changed under their mapper lock");
        };
        Ok(segments)
    }

    // Free to Reserved for a mapping `process` makes.
    pub(crate) fn claim(&self, process: ProcessRef) -> Result<Claim, ClaimRefusal> {
        let mut mappers = self.mappers.lock_leaf();
        if mappers.closed {
            return Err(ClaimRefusal::Closed);
        }
        if mappers.dma.is_some()
            && !matches!(mappers.dma, Some(DmaPages::Loaned(target)) if target == process.world())
        {
            return Err(ClaimRefusal::Denied);
        }
        for index in 0..mappers.count {
            let mapper = mappers.mapper(index);
            if let Ok(slot) = mapper.slot.next(MapperEvent::Claim) {
                *mapper = Mapper {
                    slot,
                    process: Some(process),
                };
                return Ok(Claim {
                    slot: index as u16,
                    generation: slot.generation(),
                });
            }
        }
        Err(ClaimRefusal::Full)
    }

    // `false` when the owner revoked the slot meanwhile; the mapper then takes its mapping down.
    pub(crate) fn commit(&self, claim: Claim) -> bool {
        let mut mappers = self.mappers.lock_leaf();
        let mapper = mappers.mapper(u32::from(claim.slot));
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
        let mapper = mappers.mapper(u32::from(claim.slot));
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
        mappers.idle()
    }

    pub(crate) fn revoking(&self, claim: Claim) -> bool {
        let slot = self.mappers.lock_leaf().mapper(u32::from(claim.slot)).slot;
        slot.state() == MapperState::Revoking && slot.generation() == claim.generation
    }

    // A revoking slot whose mapping is gone and flushed is free again; a repeat changes nothing.
    pub(crate) fn finish(&self, claim: Claim) {
        let mut mappers = self.mappers.lock_leaf();
        let mapper = mappers.mapper(u32::from(claim.slot));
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
            for index in 0..mappers.count {
                let mapper = mappers.mapper(index);
                let revoke = MapperEvent::Revoke(mapper.slot.generation());
                if let Ok(slot) = mapper.slot.next(revoke) {
                    mapper.slot = slot;
                }
            }
            mappers.count
        };
        for index in 0..count {
            let mapper = *self.mappers.lock_leaf().mapper(index);
            if mapper.slot.state() != MapperState::Revoking {
                continue;
            }
            let Some(process) = mapper.process else {
                panic!("a mapper slot was claimed for no space");
            };
            if let Some((_, mapper)) = process.hold() {
                mapper.revoke(context);
            }
        }
        let mut mappers = self.mappers.lock_leaf();
        (0..count).all(|index| mappers.mapper(index).slot.state() != MapperState::Revoking)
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
            let count = mappers.count;
            (0..count).any(|index| mappers.mapper(index).slot.state() == MapperState::Occupied)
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
        let blocks = self.frames.get_mut();
        for page in 0..self.pages {
            drop(slot_mut(blocks, page).take());
        }
        if let Some(world) = self.charged.get_mut().take()
            && let Some(world) = registry::hold(world)
        {
            world.code.credit(self.pages);
        }
    }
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
