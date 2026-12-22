use core::fmt;
use core::mem::ManuallyDrop;
use core::sync::atomic::{AtomicBool, AtomicU16, Ordering};

use frame_space::{
    Access, ArenaIndex, ColourCounts, LINKED_FRAMES, Link, MAX_COLOURS, Owner, Reservation,
};
pub use frame_space::{ColourMask, FrameKind};

use super::direct::DirectSpan;
use super::frame::{frame_address, zero_frame};
use super::{FRAMES, Frames, Sealing, table};
use crate::arch::current::paging::{DirectAccess, Flush, set_direct_access};
use crate::sync::ThreadContext;

const GROUPS: usize = 32;
const CAPACITY: usize = GROUPS * u64::BITS as usize;
const _: () = assert!(GROUPS <= u64::BITS as usize, "group index exceeds one word");

const FRAME_BYTES: usize = frame_space::FRAME_SIZE as usize;

const _: () = assert!(
    super::CEILING / frame_space::FRAME_SIZE <= LINKED_FRAMES as u64,
    "every managed frame fits a surrendered link"
);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ArenaId {
    index: u32,
    generation: u32,
}

impl ArenaId {
    pub const fn index(self) -> u32 {
        self.index
    }

    pub const fn generation(self) -> u32 {
        self.generation
    }

    const fn record(self) -> ArenaIndex {
        ArenaIndex::new(self.index)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    NoMemory,
    NoNode,
    Stale,
    Mask,
    Busy,
    Twice,
}

impl fmt::Display for Refused {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NoMemory => "the reservation cannot cover the request",
            Self::NoNode => "every arena node is in use",
            Self::Stale => "the arena is gone or dying",
            Self::Mask => "the colour mask lies outside the parent's",
            Self::Busy => "the arena has a scrub, earmark or frame token pending",
            Self::Twice => "the root arena already exists",
        })
    }
}

impl core::error::Error for Refused {}

#[derive(Debug)]
struct Node {
    generation: u32,
    live: bool,
    dying: bool,
    scrubbing: bool,
    earmarked: usize,
    tokens: usize,
    // The last frame surrendered, whose record links the one before it.
    surrendered: Link,
    reservation: Reservation,
}

impl Node {
    const FREE: Self = Self {
        generation: 0,
        live: false,
        dying: false,
        scrubbing: false,
        earmarked: 0,
        tokens: 0,
        surrendered: Link::END,
        reservation: Reservation::EMPTY,
    };
}

pub(super) struct Nodes {
    nodes: [Node; CAPACITY],
    occupied: [u64; GROUPS],
    full: u64,
    root: bool,
}

impl Nodes {
    #[expect(
        clippy::large_stack_arrays,
        reason = "evaluated only in the allocator's static initializer, never on a stack"
    )]
    pub(super) const fn new() -> Self {
        Self {
            nodes: [const { Node::FREE }; CAPACITY],
            occupied: [0; GROUPS],
            full: 0,
            root: false,
        }
    }

    fn live(&mut self, arena: ArenaId) -> Option<&mut Node> {
        self.nodes
            .get_mut(arena.index as usize)
            .filter(|node| node.live && node.generation == arena.generation)
    }

    // A node whose generation reached the maximum is retired, so no stale id can name it again.
    fn vacant(&self) -> Option<usize> {
        let group = self.full.trailing_ones() as usize;
        let slots = self.occupied.get(group)?;
        Some(group * 64 + slots.trailing_ones() as usize)
    }

    fn publish(&mut self, index: usize, reservation: Reservation) -> ArenaId {
        let group = index / 64;
        let slots = &mut self.occupied[group];
        *slots |= 1 << (index % 64);
        if *slots == u64::MAX {
            self.full |= 1 << group;
        }
        let node = &mut self.nodes[index];
        assert!(
            !node.live && node.generation != u32::MAX,
            "arena slot is unavailable"
        );
        node.live = true;
        node.dying = false;
        node.scrubbing = false;
        node.earmarked = 0;
        node.tokens = 0;
        node.surrendered = Link::END;
        node.reservation = reservation;
        ArenaId {
            index: index as u32,
            generation: node.generation,
        }
    }
}

pub const fn capacity() -> u32 {
    CAPACITY as u32
}

pub fn colours() -> u32 {
    super::colours().count() as u32
}

pub fn colour_mask(bits: u64) -> Option<ColourMask> {
    ColourMask::new(super::colours(), bits)
}

pub fn full_mask() -> ColourMask {
    ColourMask::full(super::colours())
}

// Leaves `ceil(slack / margin_divisor)` frames of every colour to the kernel's own allocations.
pub fn reserve_root(context: &mut ThreadContext, margin_divisor: u32) -> Result<ArenaId, Refused> {
    let _ = context;
    if margin_divisor == 0 {
        return Err(Refused::NoMemory);
    }
    let colours = super::colours();
    let mut guard = FRAMES.lock_leaf();
    let Frames { space, pool, nodes } = &mut *guard;
    if nodes.root {
        return Err(Refused::Twice);
    }
    let index = nodes.vacant().ok_or(Refused::NoNode)?;
    let mut amounts = ColourCounts::ZERO;
    for colour in 0..colours.count() {
        let slack = space
            .free_in(colours, colour)
            .saturating_sub(pool.unused(colour));
        let share = slack - slack.div_ceil(margin_divisor as usize);
        assert!(
            amounts.set(colour, share),
            "a colour below the count is in range"
        );
    }
    let mut reservation = Reservation::new(ColourMask::full(colours));
    if !space.reserve(colours, pool, &mut reservation, &amounts) {
        return Err(Refused::NoMemory);
    }
    nodes.root = true;
    Ok(nodes.publish(index, reservation))
}

pub fn donate(
    context: &mut ThreadContext,
    parent: ArenaId,
    mask: ColourMask,
    per_colour: u32,
) -> Result<ArenaId, Refused> {
    let _ = context;
    let colours = super::colours();
    let mut guard = FRAMES.lock_leaf();
    let nodes = &mut guard.nodes;
    let index = nodes.vacant().ok_or(Refused::NoNode)?;
    let parent = nodes
        .live(parent)
        .filter(|node| !node.dying)
        .ok_or(Refused::Stale)?;
    if !mask.is_within(parent.reservation.mask()) {
        return Err(Refused::Mask);
    }
    let mut amounts = ColourCounts::ZERO;
    let mut donated = 0usize;
    for colour in (0..colours.count()).filter(|&colour| mask.contains(colour)) {
        assert!(
            amounts.set(colour, per_colour as usize),
            "a colour below the count is in range"
        );
        donated += per_colour as usize;
    }
    // Earmarked frames are promised out of the parent's unused share, so a donation leaves them.
    let kept = parent.reservation.unused_total().checked_sub(donated);
    if kept.is_none_or(|kept| kept < parent.earmarked) {
        return Err(Refused::NoMemory);
    }
    let mut child = Reservation::new(mask);
    if !parent.reservation.transfer(&mut child, &amounts) {
        return Err(Refused::NoMemory);
    }
    Ok(nodes.publish(index, child))
}

// A dying arena earmarks and donates no more; what it holds still returns to it.
pub fn condemn(arena: ArenaId) {
    if let Some(node) = FRAMES.lock_leaf().nodes.live(arena) {
        node.dying = true;
    }
}

pub fn earmark(
    context: &mut ThreadContext,
    arena: ArenaId,
    frames: u32,
) -> Result<Earmark, Refused> {
    let _ = context;
    let mut guard = FRAMES.lock_leaf();
    let node = guard
        .nodes
        .live(arena)
        .filter(|node| !node.dying)
        .ok_or(Refused::Stale)?;
    let wanted = frames as usize;
    let available = node
        .reservation
        .unused_total()
        .saturating_sub(node.earmarked);
    if wanted > available {
        return Err(Refused::NoMemory);
    }
    node.earmarked += wanted;
    Ok(Earmark {
        arena,
        left: wanted,
    })
}

// Frames promised to one operation; whatever it does not take returns when it drops.
#[derive(Debug)]
pub struct Earmark {
    arena: ArenaId,
    left: usize,
}

impl Earmark {
    pub const fn arena(&self) -> ArenaId {
        self.arena
    }

    pub fn split(&mut self, frames: usize) -> Option<Self> {
        self.left = self.left.checked_sub(frames)?;
        Some(Self {
            arena: self.arena,
            left: frames,
        })
    }

    pub fn take(&mut self, kind: FrameKind) -> Option<ArenaFrame> {
        if self.left == 0 {
            return None;
        }
        let colours = super::colours();
        let frame = {
            let mut guard = FRAMES.lock_leaf();
            let Frames { space, pool, nodes } = &mut *guard;
            let Some(node) = nodes.live(self.arena) else {
                panic!("an earmark outlived its arena");
            };
            let Some(frame) = space.allocate_reserved(colours, pool, &mut node.reservation) else {
                panic!("an earmarked frame was not allocatable");
            };
            table::claim(frame, Owner::Arena(self.arena.record(), kind));
            node.earmarked -= 1;
            node.tokens += 1;
            frame
        };
        self.left -= 1;
        Some(ArenaFrame {
            frame,
            arena: self.arena,
            kind,
            mappings: Mappings::new(),
        })
    }
}

// User leaves that name a frame. Room in the token's padding only: tokens fill object pages.
#[derive(Debug)]
pub(crate) struct Mappings {
    readable: AtomicU16,
    writable: AtomicU16,
    ever: AtomicBool,
}

impl Mappings {
    const fn new() -> Self {
        Self::carrying(0, false)
    }

    const fn carrying(readable: u16, ever: bool) -> Self {
        Self {
            readable: AtomicU16::new(readable),
            writable: AtomicU16::new(0),
            ever: AtomicBool::new(ever),
        }
    }

    const fn count(&self, writable: bool) -> &AtomicU16 {
        if writable {
            &self.writable
        } else {
            &self.readable
        }
    }

    #[must_use = "a refused count admits no leaf"]
    pub(crate) fn add(&self, writable: bool) -> bool {
        self.ever.store(true, Ordering::Release);
        self.count(writable)
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                count.checked_add(1)
            })
            .is_ok()
    }

    pub(crate) fn remove(&self, writable: bool) {
        let removed =
            self.count(writable)
                .fetch_update(Ordering::AcqRel, Ordering::Acquire, |count| {
                    count.checked_sub(1)
                });
        assert!(removed.is_ok(), "a frame lost a user mapping it never had");
    }

    // Read-only leaves stay valid over a seal; a writable one would break W^X. A frame ever
    // mapped waits for every processor to pass the newest shootdown, which covers each clearing.
    fn seal(&self) -> (u16, bool, Flush) {
        assert!(
            self.writable.load(Ordering::Acquire) == 0,
            "a frame was sealed while a writable user mapping names it"
        );
        let ever = self.ever.load(Ordering::Acquire);
        let awaited = if ever {
            Flush::barrier()
        } else {
            Flush::none()
        };
        (self.readable.load(Ordering::Acquire), ever, awaited)
    }

    fn is_untouched(&self) -> bool {
        !self.ever.load(Ordering::Acquire)
    }

    fn retire(&self) -> Flush {
        let (readable, _, flush) = self.seal();
        assert!(
            readable == 0,
            "a frame left its token while a user mapping still names it"
        );
        flush
    }
}

impl Drop for Earmark {
    fn drop(&mut self) {
        if self.left == 0 {
            return;
        }
        if let Some(node) = FRAMES.lock_leaf().nodes.live(self.arena) {
            node.earmarked -= self.left;
        }
    }
}

pub const SEAL_BATCH: usize = 8;

// Writable, charged to its arena, and reached only through the direct map.
#[derive(Debug)]
pub struct ArenaFrame {
    frame: usize,
    arena: ArenaId,
    kind: FrameKind,
    mappings: Mappings,
}

impl ArenaFrame {
    pub const fn address(&self) -> super::PhysicalAddress {
        frame_address(self.frame)
    }

    pub const fn arena(&self) -> ArenaId {
        self.arena
    }

    pub const fn kind(&self) -> FrameKind {
        self.kind
    }

    pub(super) fn span(&self) -> DirectSpan<'_> {
        // SAFETY: this handle keeps the frame charged to its arena, its leaf is writable while it
        // is an `ArenaFrame`, and its bytes back no Rust value.
        let span = unsafe { DirectSpan::from_proven_run(self.address(), FRAME_BYTES as u64) };
        span.unwrap_or_else(|| panic!("an arena frame lost its direct-map address"))
    }

    #[must_use = "a refused frame write changed no bytes"]
    pub fn write_at(&mut self, at: usize, bytes: &[u8]) -> bool {
        self.span().write_at(at, bytes)
    }

    #[must_use = "a refused frame read copied no bytes"]
    pub fn read_at(&self, at: usize, into: &mut [u8]) -> bool {
        self.span().read_at(at, into)
    }

    #[must_use = "a refused frame copy changed no bytes"]
    pub fn copy_words_from(&mut self, source: &Self, range: core::ops::Range<usize>) -> bool {
        self.span().copy_words_from(&source.span(), range)
    }

    pub(crate) const fn mappings(&self) -> &Mappings {
        &self.mappings
    }

    // A table names the frames below it by their links alone; a linked frame stays charged and
    // counted as a token until `from_link` rebuilds it.
    pub(crate) fn into_link(self) -> super::PhysicalAddress {
        assert!(
            self.kind != FrameKind::ArenaObject && self.mappings.is_untouched(),
            "only a table or a data frame no user leaf ever named lives as a link"
        );
        ManuallyDrop::new(self).address()
    }

    // Whether `address` is a frame of `arena` and `kind`, as `into_link` left it.
    pub(crate) fn is_linked(
        address: super::PhysicalAddress,
        arena: ArenaId,
        kind: FrameKind,
    ) -> bool {
        let Ok(frame) = usize::try_from(address.get() / FRAME_BYTES as u64) else {
            return false;
        };
        let _guard = FRAMES.lock_leaf();
        let record = table::read(frame);
        record.owner() == Owner::Arena(arena.record(), kind) && record.access() == Access::Writable
    }

    /// # Safety
    ///
    /// `address` came from `into_link` on a token of `arena`, and no token for it was rebuilt
    /// since, so the result is the frame's only handle.
    pub(crate) unsafe fn from_link(
        address: super::PhysicalAddress,
        arena: ArenaId,
        kind: FrameKind,
    ) -> Self {
        assert!(
            Self::is_linked(address, arena, kind),
            "a link at {:#x} names no {kind:?} frame of its arena",
            address.get()
        );
        Self {
            frame: (address.get() / FRAME_BYTES as u64) as usize,
            arena,
            kind,
            mappings: Mappings::new(),
        }
    }

    pub fn surrender(self) {
        let frame = ManuallyDrop::new(self);
        frame.mappings.retire().settle();
        surrender(frame.frame, frame.arena);
    }

    pub(super) fn quarantine(self) {
        let frame = ManuallyDrop::new(self);
        frame.mappings.retire().settle();
        let colour = super::colours().of(frame.frame);
        let mut guard = FRAMES.lock_leaf();
        let Some(node) = guard.nodes.live(frame.arena) else {
            panic!("a frame token outlived its arena");
        };
        table::quarantine(frame.frame, frame.arena.record());
        assert!(
            node.reservation.detach_charged(colour),
            "an uncharged frame was quarantined"
        );
        node.tokens -= 1;
    }

    // A writable user mapping holds a count, so a frame with none left has only flushes to await.
    pub fn seal_batch(
        frames: [Option<Self>; SEAL_BATCH],
        flush: &mut Flush,
    ) -> [Option<Sealing<SealedFrame>>; SEAL_BATCH] {
        let mut awaited = Flush::none();
        let sealed = frames.map(|slot| {
            slot.map(|frame| {
                assert!(
                    frame.kind != FrameKind::Table,
                    "a page-table frame is never sealed"
                );
                let frame = ManuallyDrop::new(frame);
                let (readable, ever, prior) = frame.mappings.seal();
                awaited.merge(prior);
                SealedFrame {
                    frame: frame.frame,
                    arena: frame.arena,
                    kind: frame.kind,
                    mappings: Mappings::carrying(readable, ever),
                }
            })
        });
        {
            let _guard = FRAMES.lock_leaf();
            let addresses = sealed.iter().flatten().map(|frame| {
                table::seal(frame.frame);
                frame.address()
            });
            awaited.merge(set_direct_access(addresses, DirectAccess::ReadOnly));
        }
        flush.merge(awaited.duplicate());
        sealed.map(|slot| slot.map(|frame| Sealing::new(frame, awaited.duplicate())))
    }
}

impl Drop for ArenaFrame {
    fn drop(&mut self) {
        self.mappings.retire().settle();
        // SAFETY: this is the frame's only handle, its leaf is writable, and no user leaf or TLB
        // entry names it any more.
        unsafe { zero_frame(self.frame) };
        settle(self.frame, self.arena, Access::Writable);
    }
}

// Read-only everywhere, the direct map included; it becomes writable only by being released.
#[derive(Debug)]
pub struct SealedFrame {
    frame: usize,
    arena: ArenaId,
    kind: FrameKind,
    mappings: Mappings,
}

impl SealedFrame {
    pub const fn address(&self) -> super::PhysicalAddress {
        frame_address(self.frame)
    }

    pub const fn arena(&self) -> ArenaId {
        self.arena
    }

    pub const fn kind(&self) -> FrameKind {
        self.kind
    }

    pub(crate) const fn mappings(&self) -> &Mappings {
        &self.mappings
    }

    fn span(&self) -> Option<DirectSpan<'_>> {
        // SAFETY: this handle keeps the frame charged and sealed, its bytes back no Rust value, and
        // the span is only read.
        unsafe { DirectSpan::from_proven_run(self.address(), FRAME_BYTES as u64) }
    }

    #[must_use = "a refused frame read copied no bytes"]
    pub fn read_at(&self, at: usize, into: &mut [u8]) -> bool {
        self.span().is_some_and(|span| span.read_at(at, into))
    }

    #[must_use = "a refused sealed frame copy changed no bytes"]
    pub fn copy_to(&self, into: &mut ArenaFrame) -> bool {
        self.span()
            .is_some_and(|span| into.span().copy_words_from(&span, 0..FRAME_BYTES))
    }

    // The caller must already have removed every mapping of the frame and waited for that flush.
    pub fn release(self, flush: &mut Flush) {
        let frame = ManuallyDrop::new(self);
        frame.mappings.retire().settle();
        release_sealed(frame.frame, frame.arena, flush);
    }
}

impl Drop for SealedFrame {
    fn drop(&mut self) {
        self.mappings.retire().settle();
        let mut flush = Flush::none();
        release_sealed(self.frame, self.arena, &mut flush);
        assert!(
            flush.is_complete(),
            "a dropped sealed frame awaits a flush its drop cannot wait for"
        );
    }
}

// The record goes free before the leaf turns writable, so no sealed frame is ever writable.
fn release_sealed(frame: usize, arena: ArenaId, flush: &mut Flush) {
    {
        let _guard = FRAMES.lock_leaf();
        let previous = table::read(frame);
        assert!(
            matches!(previous.owner(), Owner::Arena(index, _) if index == arena.record())
                && previous.access() == Access::Sealed,
            "frame {frame} was released as sealed while it is {previous:?}"
        );
        table::release(frame);
        flush.merge(set_direct_access(
            [frame_address(frame)],
            DirectAccess::Writable,
        ));
    }
    // SAFETY: the frame is still charged and taken, this is its only handle, and it is writable.
    unsafe { zero_frame(frame) };
    settle(frame, arena, Access::Sealed);
}

// Returns a zeroed frame to the bitmap and to its arena's reservation.
fn settle(frame: usize, arena: ArenaId, was: Access) {
    let colours = super::colours();
    let mut guard = FRAMES.lock_leaf();
    let Frames { space, pool, nodes } = &mut *guard;
    let Some(node) = nodes.live(arena) else {
        panic!("an arena frame outlived its arena");
    };
    if was == Access::Writable {
        let previous = table::read(frame);
        assert!(
            matches!(previous.owner(), Owner::Arena(index, _) if index == arena.record())
                && previous.access() == Access::Writable,
            "frame {frame} was released by arena {} while it is {previous:?}",
            arena.index
        );
        table::release(frame);
    }
    let freed = space.free_reserved(frame, colours, pool, &mut node.reservation);
    assert!(
        freed.is_ok(),
        "arena frame {frame} was not charged: {freed:?}"
    );
    node.tokens -= 1;
}

// Ends a token in constant time; its frame stays charged on the arena's surrendered list, and its
// bytes untouched for a processor that may still walk it, until `dissolve` zeroes and frees it.
fn surrender(frame: usize, arena: ArenaId) {
    let Some(link) = Link::to(frame) else {
        panic!("frame {frame} lies beyond a surrendered link");
    };
    let mut guard = FRAMES.lock_leaf();
    let Some(node) = guard.nodes.live(arena) else {
        panic!("a frame token outlived its arena");
    };
    table::surrender(frame, arena.record(), node.surrendered);
    node.surrendered = link;
    node.tokens -= 1;
}

pub fn release(frame: ArenaFrame) {
    drop(frame);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Dissolved {
    Progress,
    Done,
}

// Refuses until every token is released or surrendered, so no safe handle reaches what it frees
// and every frame still charged is on the surrendered list; frees at most `budget` per call.
pub fn dissolve(arena: ArenaId, heir: ArenaId, budget: u32) -> Result<Dissolved, Refused> {
    let first = {
        let mut guard = FRAMES.lock_leaf();
        let nodes = &mut guard.nodes;
        if arena == heir || nodes.live(heir).is_none() {
            return Err(Refused::Stale);
        }
        let node = nodes.live(arena).ok_or(Refused::Stale)?;
        if node.earmarked != 0 || node.tokens != 0 || node.scrubbing {
            return Err(Refused::Busy);
        }
        node.dying = true;
        node.scrubbing = true;
        node.surrendered
    };
    let scrubbed = scrub_prefix(arena, first, budget);
    let colours = super::colours();
    let mut guard = FRAMES.lock_leaf();
    let Frames { space, pool, nodes } = &mut *guard;
    let heir_live = nodes.live(heir).is_some();
    let Some(node) = nodes.live(arena) else {
        panic!("a scrubbing arena was retired");
    };
    assert!(
        node.scrubbing && node.surrendered == first,
        "an arena's surrendered list changed under its scrubber"
    );
    node.scrubbing = false;
    if !heir_live {
        return Err(Refused::Stale);
    }
    for _ in 0..scrubbed {
        let Some(frame) = node.surrendered.frame() else {
            panic!("an arena's surrendered list ended before the scrubbed prefix");
        };
        node.surrendered = surrendered_next(arena, frame, table::release(frame).owner());
        let freed = space.free_reserved(frame, colours, pool, &mut node.reservation);
        assert!(
            freed.is_ok(),
            "arena frame {frame} was not charged: {freed:?}"
        );
    }
    if node.surrendered.frame().is_some() {
        return Ok(Dissolved::Progress);
    }
    assert!(
        !holds_frames(&node.reservation),
        "arena {} holds a charged frame its surrendered list does not name",
        arena.index
    );
    let mut reservation = core::mem::replace(&mut node.reservation, Reservation::EMPTY);
    let Some(heir) = nodes.live(heir) else {
        panic!("a checked heir vanished under the frame lock");
    };
    if !reservation.return_to(&mut heir.reservation) {
        let Some(node) = nodes.live(arena) else {
            panic!("a dissolving arena vanished under the frame lock");
        };
        node.reservation = reservation;
        return Err(Refused::Mask);
    }
    let node = &mut nodes.nodes[arena.index as usize];
    node.live = false;
    node.dying = false;
    node.generation = node.generation.saturating_add(1);
    if node.generation != u32::MAX {
        let index = arena.index as usize;
        nodes.occupied[index / 64] &= !(1 << (index % 64));
        nodes.full &= !(1 << (index / 64));
    }
    Ok(Dissolved::Done)
}

fn scrub_prefix(arena: ArenaId, mut at: Link, budget: u32) -> u32 {
    for scrubbed in 0..budget {
        let Some(frame) = at.frame() else {
            return scrubbed;
        };
        at = surrendered_next(arena, frame, table::read(frame).owner());
        // SAFETY: the only dissolver holds this prefix, no tokens or earmarks remain, and a
        // surrendered frame has a writable leaf and stays taken until the scrub is published.
        unsafe { zero_frame(frame) };
    }
    budget
}

fn surrendered_next(arena: ArenaId, frame: usize, owner: Owner) -> Link {
    match owner {
        Owner::Surrendered(index, _, next) if index == arena.record() => next,
        _ => panic!(
            "frame {frame} on arena {}'s surrendered list has owner {owner:?}",
            arena.index
        ),
    }
}

// Every frame record naming an arena is counted in its reservation's `used`, so none left is zero.
fn holds_frames(reservation: &Reservation) -> bool {
    (0..MAX_COLOURS).any(|colour| reservation.used(colour) != 0)
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Usage {
    reserved: ColourCounts,
    used: ColourCounts,
}

impl Usage {
    pub const fn reserved_in(&self, colour: usize) -> usize {
        self.reserved.get(colour)
    }

    pub const fn used_in(&self, colour: usize) -> usize {
        self.used.get(colour)
    }

    pub fn reserved(&self) -> usize {
        (0..MAX_COLOURS)
            .map(|colour| self.reserved.get(colour))
            .sum()
    }

    pub fn used(&self) -> usize {
        (0..MAX_COLOURS).map(|colour| self.used.get(colour)).sum()
    }
}

pub fn usage(arena: ArenaId) -> Option<Usage> {
    let mut guard = FRAMES.lock_leaf();
    let node = guard.nodes.live(arena)?;
    let mut usage = Usage {
        reserved: ColourCounts::ZERO,
        used: ColourCounts::ZERO,
    };
    for colour in 0..MAX_COLOURS {
        let reserved = usage
            .reserved
            .set(colour, node.reservation.reserved(colour));
        let used = usage.used.set(colour, node.reservation.used(colour));
        assert!(reserved && used, "a colour below the maximum is in range");
    }
    Some(usage)
}
