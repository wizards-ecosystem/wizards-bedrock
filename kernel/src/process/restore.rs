use core::sync::atomic::Ordering;

use native_abi::Rights;
use native_abi::ring::status;
use wost::arch::current::interrupt::UserRegisters;
use wost::arch::current::task;
use wost::mm::pool;
use wost::mm::slab::Hold;

use super::{Objects, ObservationRef, Process, ProcessRef, spawn};
use crate::handle::{Table, TableImage, TableRef};
use crate::interrupts::UserIsolation;
use crate::memory::MemoryObject;
use crate::queue::{QueueRef, RingImage};
use crate::space::Image;
use crate::thread::{self, Start, ThreadContext};
use crate::user::Launch;
use crate::world::archive::{Read, Write};
use crate::world::{
    MappingPermit, ObservationPool, ProcessPool, Recording, TablePool, World, registry,
};

#[derive(Clone, Copy, Debug)]
pub(super) struct Continuation {
    entry: u64,
    stack: u64,
    base: u64,
}

#[derive(Debug)]
#[must_use = "the checkpoint continuation stays parked only while the guard is held"]
pub(crate) struct CheckpointPark<'process>(&'process Process);

impl Drop for CheckpointPark<'_> {
    fn drop(&mut self) {
        self.0.life.lock_leaf().continuation = None;
    }
}

impl Process {
    pub(crate) fn park(&self, registers: &UserRegisters<'_>) -> Option<CheckpointPark<'_>> {
        {
            let life = self.life.lock_leaf();
            if life.threads != 1 || life.ending.is_some() || life.continuation.is_some() {
                return None;
            }
        }
        if !self
            .objects
            .ring
            .hold()
            .is_some_and(|queue| queue.drained())
        {
            return None;
        }
        let mut life = self.life.lock_leaf();
        if life.threads != 1 || life.ending.is_some() || life.continuation.is_some() {
            return None;
        }
        life.continuation = Some(Continuation {
            entry: registers.instruction_pointer(),
            stack: registers.stack_pointer(),
            base: task::read_thread_base(),
        });
        Some(CheckpointPark(self))
    }

    // Whether a capture of the parked process is admitted by where its thread goes on.
    pub(crate) fn admits_parked(
        &self,
        context: &mut ThreadContext,
        world: &World,
        permit: &MappingPermit<'_>,
    ) -> bool {
        let continuation = self.life.lock_leaf().continuation;
        continuation.is_some_and(|Continuation { entry, stack, .. }| {
            self.with_space(context, permit, |_, space| {
                space.admits_thread(world, entry, stack)
            })
            .unwrap_or(false)
        })
    }
}

#[derive(Debug)]
pub(crate) struct Frozen {
    continuation: Continuation,
    table: TableImage,
    ring: RingImage,
    space: Image,
    event: u64,
}

impl Frozen {
    pub(crate) fn reconnect_slot(&self) -> Option<(u32, Rights)> {
        self.table.reconnect_slot()
    }

    pub(crate) const fn has_guest(&self) -> bool {
        self.table.has_guest()
    }

    pub(crate) fn diff(
        &self,
        owner: &World,
        other: &Self,
        address: u64,
    ) -> Result<(usize, usize), u32> {
        self.space.diff(owner, &other.space, address)
    }

    pub(crate) fn sealed_page(
        &self,
        owner: &World,
        address: u64,
    ) -> Result<(Hold<MemoryObject>, u64), u32> {
        self.space.sealed_page(owner, address)
    }

    pub(crate) fn save(&self, out: &mut impl Write, preceding: Option<&Self>) -> Result<(), u32> {
        out.u64(self.continuation.entry)?;
        out.u64(self.continuation.stack)?;
        out.u64(self.continuation.base)?;
        out.u64(self.event)?;
        self.table.save(out)?;
        self.ring.save(out)?;
        self.space
            .save(out, preceding.map(|process| &process.space))
    }

    pub(crate) fn load(
        context: &mut ThreadContext,
        owner: &World,
        input: &mut impl Read,
        handles: u32,
        preceding: Option<&Self>,
    ) -> Result<Self, u32> {
        let continuation = Continuation {
            entry: input.u64()?,
            stack: input.u64()?,
            base: input.u64()?,
        };
        let event = input.u64()?;
        if event > ProcessRef::LAST_EVENT {
            return Err(status::BAD_BUFFER);
        }
        let table = TableImage::load(context, owner, input, handles)?;
        let ring = RingImage::load(context, owner, input)?;
        let space = Image::load(
            context,
            owner,
            input,
            preceding.map(|process| &process.space),
        )?;
        Ok(Self {
            continuation,
            event,
            table,
            ring,
            space,
        })
    }

    pub(crate) fn capture(
        context: &mut ThreadContext,
        owner: &World,
        from: &World,
        permit: &MappingPermit<'_>,
        process: &Process,
        preceding: Option<&Self>,
    ) -> Result<Self, u32> {
        let continuation = process.life.lock_leaf().continuation.ok_or(status::BUSY)?;
        let (_, table) = process.objects.table.hold().ok_or(status::DEAD)?;
        let ring = process
            .objects
            .ring
            .hold()
            .ok_or(status::DEAD)?
            .capture(context, owner)?;
        let (table, space) = process
            .with_space(context, permit, |context, space| {
                if !space.admits_thread(from, continuation.entry, continuation.stack) {
                    return Err(status::DENIED);
                }
                let prior = preceding.map(|process| &process.space);
                let mut image = Image::capture(context, from, permit, owner, space, prior)?;
                let handles = (space, &mut image);
                let table = TableImage::capture(context, owner, from, &table, handles)?;
                Ok((table, image))
            })
            .ok_or(status::BUSY)??;
        Ok(Self {
            continuation,
            table,
            ring,
            space,
            event: process.event.load(Ordering::Acquire),
        })
    }

    pub(crate) fn restore(
        &self,
        context: &mut ThreadContext,
        owner: &World,
        world: &World,
        (identity, goes_on): (u64, bool),
    ) -> Result<(ObservationRef, thread::Unstarted, TableRef), u32> {
        let isolated = match crate::interrupts::user_isolation() {
            UserIsolation::Closed => return Err(status::DENIED),
            UserIsolation::Shared => false,
            UserIsolation::Paired => true,
        };
        let addresses = self.space.shared_addresses()?;
        let node = world.node();
        let permit = world.mapping_read(context).ok_or(status::DEAD)?;
        let thread = thread::reserve(context, node).map_err(|_| status::NO_MEMORY)?;
        let mut observer =
            ObservationPool::earmark(context, owner.arena(), 1).map_err(|_| status::NO_MEMORY)?;
        let frames = TablePool::frames_for(1)
            .and_then(|n| n.checked_add(Table::frames_for(world.handles())))
            .and_then(|n| n.checked_add(QueueRef::frames_for()?))
            .and_then(|n| n.checked_add(ProcessPool::frames_for(1)?))
            .ok_or(status::NO_MEMORY)?;
        let mut earmark =
            pool::earmark(context, world.arena(), frames).map_err(|_| status::NO_MEMORY)?;
        let time_page = registry::clock(node)
            .and_then(crate::timepage::WorldClock::frame)
            .ok_or(status::DEAD)?;
        let mixer = world.mixer();
        let rekey = self.table.rekey(mixer);
        // The world itself, whose program already holds handles for this table.
        if goes_on && rekey != 0 {
            return Err(status::DENIED);
        }
        let shared = self
            .ring
            .restore(&mut earmark, (!goes_on).then_some(rekey))?;
        let (ring_page, data_page) = shared.frames();
        let (mut space, mut mapping_tables) =
            self.space
                .restore(context, owner, world, (isolated, goes_on))?;
        let Continuation { entry, stack, .. } = self.continuation;
        if !space.admits_thread(world, entry, stack) {
            spawn::dismantle(context, world, space, None);
            return Err(status::DENIED);
        }
        for (at, page) in addresses.into_iter().zip([ring_page, data_page, time_page]) {
            if space.share(&mut mapping_tables, at, page).is_err() {
                spawn::dismantle(context, world, space, None);
                return Err(status::NO_MEMORY);
            }
        }
        drop(mapping_tables);
        let restored = self.table.restore(
            context,
            &mut earmark,
            (owner, world),
            (&mut space, &self.space),
            mixer,
        );
        let table = match restored {
            Ok(table) => table,
            Err(reason) => {
                spawn::dismantle(context, world, space, None);
                return Err(reason);
            }
        };
        let Ok(binding) = space.address().bind() else {
            assert!(table.destroy(), "an unpublished table was borrowed");
            spawn::dismantle(context, world, space, None);
            return Err(status::NO_MEMORY);
        };
        let [ring, data, time] = addresses;
        let argument = if goes_on { 0 } else { identity };
        let launch = Launch {
            entry,
            stack,
            argument,
            operand: 0,
            bootstrap_handle: 0,
            which: identity,
            root: space.address().root(),
            ring,
            data,
            time,
        };
        let objects = Objects {
            ring: QueueRef::create(&mut earmark, node, world, shared),
            table,
        };
        let observation = ObservationRef::create(&mut observer, owner.node(), owner);
        let process = ProcessRef::create(
            &mut earmark,
            node,
            world,
            launch,
            observation.observer(),
            objects,
        );
        let mut seat = Some(space);
        let start = Start {
            entry,
            stack,
            argument,
        };
        let prepared = thread::prepare_in_space(
            context,
            "resume",
            if goes_on { resume_inside } else { resume },
            binding.with_counter(world.counter()),
            (process, Some(start)),
            Some(thread),
            |_| {
                let Some((_, held)) = process.hold() else {
                    return false;
                };
                let Some(space) = seat.take() else {
                    return false;
                };
                held.commit(&permit, space, 0);
                process.record_start();
                held.life.lock_leaf().continuation = Some(self.continuation);
                held.event.store(self.event, Ordering::Release);
                true
            },
        );
        match prepared {
            Ok(thread) => Ok((observation, thread, table)),
            Err(failure) => {
                assert!(process.destroy(), "an unstarted clone was borrowed");
                if let Some(space) = seat {
                    spawn::dismantle(context, world, space, Some(failure.authority));
                }
                Err(status::NO_MEMORY)
            }
        }
    }
}

fn resume(context: &mut ThreadContext, arg: usize) {
    continue_from(context);
    crate::user::begin(context, arg);
}

// The rest of the `Checkpoint` that the captured world is in.
fn resume_inside(context: &mut ThreadContext, _: usize) {
    continue_from(context);
    let is_served = Recording::current()
        .zip(thread::current_process().and_then(|here| registry::clock(here.world())))
        .is_some_and(|(recording, clock)| recording.turn(context, clock));
    match thread::current_start() {
        Some(start) if is_served => crate::user::go_on(context, start),
        _ => thread::retire(context),
    }
}

fn continue_from(context: &mut ThreadContext) {
    let ready = thread::current_process().and_then(|here| {
        let (_world, process) = here.hold()?;
        process.life.lock_leaf().continuation.take()
    });
    if !ready.is_some_and(|saved| task::set_thread_base(saved.base)) {
        thread::retire(context);
    }
}
