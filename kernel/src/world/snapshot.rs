use native_abi::Rights;
use native_abi::replay::Start;
use native_abi::ring::status;
use native_abi::snapshot::IDENTITY_BYTES;
use world_tree::archive::{self, Format, Header};
use world_tree::{Installation, Limits, NodeRef, WorldState};
use wost::arch::current::cpu::CounterAccess;
use wost::mm::pool;
use wost::mm::slab::Blank;

use super::archive::{Archive, Digest, Read, Receipt, Size, Write};
use super::{Recording, Request, Time, World, recording, registry};
use crate::arena::{Local, Pages, Pool};
use crate::channel::{self, Endpoint, Peer};
use crate::memory::MemoryObject;
use crate::process::{Frozen, Observation, ObservationRef};
use crate::thread::{ThreadContext, Unstarted};

mod transfer;

#[derive(Debug)]
struct Slot<T>(Option<T>);

impl<T> Blank for Slot<T> {
    const BLANK: Self = Self(None);
}

#[derive(Debug)]
pub(super) struct Set<T> {
    slots: Pages<Slot<T>>,
    installation: Installation,
}

impl<T> Set<T> {
    fn build(
        context: &mut ThreadContext,
        owner: &World,
        count: u32,
        limits: Limits,
        mut make: impl FnMut(&mut ThreadContext, u32, &Self) -> Result<T, u32>,
    ) -> Result<Self, u32> {
        let installation = Installation::new(count, limits.threads.min(object_pool::PAGES))
            .ok_or(status::BAD_BUFFER)?;
        let frames = Pages::<Slot<T>>::frames_for(count);
        let mut earmark =
            pool::earmark(context, owner.arena(), frames).map_err(|_| status::NO_MEMORY)?;
        let mut set = Self {
            slots: Pages::build(&mut earmark, count),
            installation,
        };
        while let Some(index) = set.installation.next_index() {
            let value = make(context, index, &set)?;
            let slot = set.slots.get_mut(index).ok_or(status::NOT_FOUND)?;
            if !set.installation.install(index, &mut slot.0, value) {
                return Err(status::BUSY);
            }
        }
        Ok(set)
    }

    fn get(&self, index: u32) -> Result<&T, u32> {
        self.slots
            .get(index)
            .and_then(|slot| slot.0.as_ref())
            .ok_or(status::NOT_FOUND)
    }

    fn preceding(&self, index: u32) -> Result<Option<&T>, u32> {
        index.checked_sub(1).map(|i| self.get(i)).transpose()
    }
}

impl<T> Drop for Set<T> {
    fn drop(&mut self) {
        for i in 0..self.installation.installed() {
            if let Some(slot) = self.slots.get_mut(i) {
                drop(slot.0.take());
            }
        }
    }
}

#[derive(Debug)]
pub(super) struct Restored {
    observation: ObservationRef,
    pending: Option<Unstarted>,
}

pub(super) type Observations = Set<Restored>;

#[derive(Debug)]
pub(crate) struct Snapshot(Backing);

#[derive(Debug)]
enum Backing {
    Resident(Image),
    Stored(Receipt),
}

#[derive(Debug)]
struct Image {
    request: Request,
    elapsed: u64,
    processes: Set<Frozen>,
    // Drawn at capture, so a log names the image its replays start from. An import has the one its
    // stream names.
    identity: [u8; IDENTITY_BYTES],
}

fn draw_identity() -> Result<[u8; IDENTITY_BYTES], u32> {
    let mut identity = [0; IDENTITY_BYTES];
    crate::random::fill(&mut identity).map_err(|_| status::UNAVAILABLE)?;
    Ok(identity)
}

struct Capture<'a>(&'a World);

impl Drop for Capture<'_> {
    fn drop(&mut self) {
        self.0.life.lock_leaf().capturing = false;
    }
}

pub(crate) fn capture(
    context: &mut ThreadContext,
    owner: &World,
    node: NodeRef,
) -> Result<(Local<Snapshot>, u32), u32> {
    let world = registry::hold(node).ok_or(status::DEAD)?;
    if world.path.nearest(0) != Some(owner.node()) || Some(owner.node()) != super::root() {
        return Err(status::DENIED);
    }
    // A clone is a child of the root and takes its policy, none, so it would escape this one.
    if world.policy().is_some() {
        return Err(status::DENIED);
    }
    if registry::state(node) != Some(WorldState::Live) {
        return Err(status::DEAD);
    }
    let permit = world.mapping_write(context).ok_or(status::DEAD)?;
    let count = {
        let mut life = world.life.lock_leaf();
        if registry::state(node) != Some(WorldState::Live) {
            return Err(status::DEAD);
        }
        if life.capturing {
            return Err(status::BUSY);
        }
        let count = life.barrier.frozen().ok_or(status::BUSY)?;
        life.capturing = true;
        count
    };
    let _capture = Capture(&world);
    let clock = registry::clock(node).ok_or(status::DEAD)?;
    let donation = world.donation.ok_or(status::DENIED)?;
    let mut mask = 0;
    for colour in 0..pool::colours() as usize {
        if donation.mask.contains(colour) {
            mask |= 1u64 << colour;
        }
    }
    let request = Request {
        mask,
        per_colour: donation.per_colour,
        limits: world.limits,
        time: Time {
            precision_ns: clock.precision_ns(),
            counter: world.counter(),
            recording: None,
        },
        code_pages: 0,
    };
    let mut last = None;
    let processes = Set::build(
        context,
        owner,
        count,
        world.limits,
        |context, index, set| {
            let at = world.processes.after(last).ok_or(status::BUSY)?;
            let process = world.processes.hold(at).ok_or(status::BUSY)?;
            last = Some(at);
            Frozen::capture(
                context,
                owner,
                &world,
                &permit,
                &process,
                set.preceding(index)?,
            )
        },
    )?;
    if world.processes.after(last).is_some() || registry::state(node) != Some(WorldState::Live) {
        return Err(status::BUSY);
    }
    let image = Image {
        request,
        elapsed: clock.captured_ns(),
        processes,
        identity: draw_identity()?,
    };
    let mut earmark =
        Pool::<Snapshot, 8>::earmark(context, owner.arena(), 1).map_err(|_| status::NO_MEMORY)?;
    if let Some(recording) = world.recording() {
        recording.captured(image.identity);
    }
    let snapshot = owner
        .snapshots
        .insert(&mut earmark, || Snapshot(Backing::Resident(image)));
    Ok((snapshot, count))
}

pub(crate) fn release(world: &World, local: Local<Snapshot>) {
    if let Err(reason) = world.snapshots.destroy(local) {
        panic!("a snapshot lost its counted reference: {reason}");
    }
}

// An endpoint moves into the first process's reconnect slot, and stays the caller's on a refusal.
pub(crate) fn instantiate(
    context: &mut ThreadContext,
    owner: &World,
    local: Local<Snapshot>,
    endpoint: Option<Local<Endpoint>>,
    recording: Option<Recording>,
) -> Result<(NodeRef, u64), u32> {
    with_snapshot(owner, local, |backing| match backing {
        Backing::Resident(image) => image.instantiate(context, owner, endpoint, recording),
        Backing::Stored(_) => Err(status::DENIED),
    })
}

pub(crate) fn reconnect_rights(owner: &World, local: Local<Snapshot>) -> Result<Rights, u32> {
    with_snapshot(owner, local, |backing| match backing {
        Backing::Resident(image) => {
            let (_, rights) = image
                .processes
                .get(0)?
                .reconnect_slot()
                .ok_or(status::DENIED)?;
            Ok(rights)
        }
        Backing::Stored(_) => Err(status::DENIED),
    })
}

pub(crate) fn diff(
    owner: &World,
    left: Local<Snapshot>,
    right: Local<Snapshot>,
    index: u32,
    address: u64,
) -> Result<(usize, usize), u32> {
    with_snapshot(owner, left, |left| {
        with_snapshot(owner, right, |right| {
            let (Backing::Resident(a), Backing::Resident(b)) = (left, right) else {
                return Err(status::DENIED);
            };
            a.processes
                .get(index)?
                .diff(owner, b.processes.get(index)?, address)
        })
    })
}

pub(crate) const DIGEST_BYTES: usize = 32;

pub(crate) fn digest(owner: &World, local: Local<Snapshot>) -> Result<[u8; DIGEST_BYTES], u32> {
    with_snapshot(owner, local, |backing| {
        let Backing::Resident(image) = backing else {
            return Err(status::DENIED);
        };
        let mut digest = Digest::new();
        image.save(&mut digest)?;
        Ok(digest.finish())
    })
}

pub(crate) fn save(
    context: &mut ThreadContext,
    owner: &World,
    local: Local<Snapshot>,
) -> Result<(Local<Snapshot>, u64), u32> {
    let mut earmark =
        Pool::<Snapshot, 8>::earmark(context, owner.arena(), 1).map_err(|_| status::NO_MEMORY)?;
    let receipt = with_snapshot(owner, local, |backing| {
        let Backing::Resident(image) = backing else {
            return Err(status::DENIED);
        };
        let mut size = Size(0);
        image.save(&mut size)?;
        super::archive::admit_store()?;
        let mut archive = Archive::new(context, owner, size)?;
        image.save(&mut archive)?;
        archive.publish()
    })?;
    let bytes = receipt.bytes;
    let snapshot = owner
        .snapshots
        .insert(&mut earmark, || Snapshot(Backing::Stored(receipt)));
    Ok((snapshot, bytes))
}

// Writes the snapshot, or what differs from `base`, to the start of `into`, which the caller keeps a
// writer on. A stream that does not fit is refused with its length.
pub(crate) fn export(
    owner: &World,
    local: Local<Snapshot>,
    base: Option<Local<Snapshot>>,
    into: &MemoryObject,
) -> Result<u64, (u32, u64)> {
    with_resident(owner, Some(local), |image| {
        with_resident(owner, base, |base| {
            let image = image.ok_or(status::DENIED)?;
            Ok(image.export(owner, base, into))
        })
    })
    .map_err(|code| (code, 0))?
    .map_err(|refusal| match refusal {
        transfer::Refusal::Status(code) => (code, 0),
        transfer::Refusal::TooSmall(length) => (status::TOO_SMALL, length),
    })
}

// Makes a snapshot from the first `end` bytes of `from`. Completes with its process count.
pub(crate) fn import(
    context: &mut ThreadContext,
    owner: &World,
    base: Option<Local<Snapshot>>,
    from: &MemoryObject,
    end: u64,
) -> Result<(Local<Snapshot>, u32), u32> {
    let image = with_resident(owner, base, |base| {
        Image::import(context, owner, base, from, end)
    })?;
    let mut earmark =
        Pool::<Snapshot, 8>::earmark(context, owner.arena(), 1).map_err(|_| status::NO_MEMORY)?;
    let count = image.processes.installation.installed();
    let snapshot = owner
        .snapshots
        .insert(&mut earmark, || Snapshot(Backing::Resident(image)));
    Ok((snapshot, count))
}

fn with_resident<T>(
    owner: &World,
    local: Option<Local<Snapshot>>,
    operation: impl FnOnce(Option<&Image>) -> Result<T, u32>,
) -> Result<T, u32> {
    let Some(local) = local else {
        return operation(None);
    };
    with_snapshot(owner, local, |backing| match backing {
        Backing::Resident(image) => operation(Some(image)),
        Backing::Stored(_) => Err(status::DENIED),
    })
}

pub(crate) fn load(
    context: &mut ThreadContext,
    owner: &World,
    local: Local<Snapshot>,
) -> Result<(NodeRef, u64), u32> {
    with_snapshot(owner, local, |backing| {
        let Backing::Stored(receipt) = backing else {
            return Err(status::DENIED);
        };
        let mut archive = Archive::recover(context, owner, receipt)?;
        let image = Image::load(context, owner, &mut archive, draw_identity()?)?;
        archive.finished()?;
        drop(archive);
        image.instantiate(context, owner, None, None)
    })
}

fn with_snapshot<T>(
    owner: &World,
    local: Local<Snapshot>,
    operation: impl FnOnce(&Backing) -> Result<T, u32>,
) -> Result<T, u32> {
    owner
        .snapshots
        .acquire(local)
        .map_err(|_| status::BAD_HANDLE)?;
    let result = (|| {
        let snapshot = owner.snapshots.hold(local).ok_or(status::DEAD)?;
        operation(&snapshot.0)
    })();
    release(owner, local);
    result
}

const FORMAT: Format = Format {
    ring: native_abi::ring::VERSION,
    entry: native_abi::entry::VERSION,
};

impl Image {
    fn save(&self, out: &mut impl Write) -> Result<(), u32> {
        let header = Header {
            per_colour: self.request.per_colour,
            mask: self.request.mask,
            limits: self.request.limits,
            precision_ns: self.request.time.precision_ns,
            raw_counter: self.request.time.counter == CounterAccess::Raw,
            elapsed: self.elapsed,
            processes: self.processes.installation.installed(),
        };
        out.bytes(&FORMAT.encode(header).ok_or(status::BAD_BUFFER)?)?;
        for index in 0..header.processes {
            out.process(index);
            self.processes
                .get(index)?
                .save(out, self.processes.preceding(index)?)?;
        }
        Ok(())
    }

    fn load(
        context: &mut ThreadContext,
        owner: &World,
        input: &mut impl Read,
        identity: [u8; IDENTITY_BYTES],
    ) -> Result<Self, u32> {
        let mut bytes = [0; archive::BYTES];
        input.bytes(&mut bytes)?;
        let Header {
            per_colour,
            mask,
            limits,
            precision_ns,
            raw_counter,
            elapsed,
            processes: count,
        } = FORMAT.decode(&bytes).ok_or(status::BAD_BUFFER)?;
        if !crate::timepage::is_ladder_precision(precision_ns) {
            return Err(status::BAD_BUFFER);
        }
        let counter = if raw_counter {
            CounterAccess::Raw
        } else {
            CounterAccess::Trapped
        };
        let request = Request {
            per_colour,
            mask,
            limits,
            time: Time {
                precision_ns,
                counter,
                recording: None,
            },
            code_pages: 0,
        };
        let processes = Set::build(context, owner, count, limits, |context, index, set| {
            input.process(index);
            Frozen::load(context, owner, input, limits.handles, set.preceding(index)?)
        })?;
        Ok(Self {
            request,
            elapsed,
            processes,
            identity,
        })
    }

    fn instantiate(
        &self,
        context: &mut ThreadContext,
        owner: &World,
        endpoint: Option<Local<Endpoint>>,
        recording: Option<Recording>,
    ) -> Result<(NodeRef, u64), u32> {
        let processes = self.processes.installation.installed();
        let Request { limits, time, .. } = self.request;
        if recording.is_some()
            && !recording::admits_world(
                limits,
                time.counter,
                processes,
                self.processes.get(0)?.has_guest(),
            )
        {
            return Err(status::DENIED);
        }
        let mut start = recording.map_or(Ok(None), Recording::begin)?;
        if let Some(start) = &mut start
            && (start.snapshot != self.identity
                || start.origin_ns < self.elapsed
                || (start.goes_on && start.origin_ns != self.elapsed)
                || !start.origin_ns.is_multiple_of(time.precision_ns)
                || endpoint.is_some()
                || (start.is_connected && self.processes.get(0)?.reconnect_slot().is_none()))
        {
            wost::mm::wipe(&mut start.key);
            return Err(status::DENIED);
        }
        let request = Request {
            time: Time { recording, ..time },
            ..self.request
        };
        let key = start.as_ref().map(|start| &start.key);
        let created = super::create::create_keyed(context, owner.node(), request, key);
        if let Some(start) = &mut start {
            wost::mm::wipe(&mut start.key);
        }
        let node = created.map_err(|reason| match reason {
            super::Refusal::NoMemory => status::NO_MEMORY,
            super::Refusal::Limit => status::LIMIT,
            super::Refusal::Denied => status::DENIED,
            super::Refusal::Dead => status::DEAD,
            super::Refusal::NoQuota => status::NO_QUOTA,
        })?;
        let identity = self
            .restore(context, owner, node, endpoint, start)
            .inspect_err(|_| {
                super::kill(node);
            })?;
        Ok((node, identity))
    }

    fn restore(
        &self,
        context: &mut ThreadContext,
        owner: &World,
        node: NodeRef,
        endpoint: Option<Local<Endpoint>>,
        start: Option<Start>,
    ) -> Result<u64, u32> {
        let identity = match &start {
            Some(start) => start.identity.get(),
            None => node.clone_identity().ok_or(status::LIMIT)?,
        };
        let world = super::restoring(node).map_err(|_| status::DEAD)?;
        let clock = registry::clock(node).ok_or(status::DEAD)?;
        clock.inherit(
            self.elapsed,
            identity,
            start.as_ref().map(|start| start.origin_ns),
        );
        let recording = world.recording();
        if let Some(recording) = recording {
            recording.attach(&world, identity).ok_or(status::DEAD)?;
            if start.is_none() {
                let origin = (self.identity, endpoint.is_some());
                recording.start(clock, origin).ok_or(status::DEAD)?;
            }
        }
        let goes_on = start.as_ref().is_some_and(|start| start.goes_on);
        let count = self.processes.installation.installed();
        let mut first = None;
        let observations =
            Set::build(context, &world, count, world.limits, |context, index, _| {
                let (observation, thread, table) = self.processes.get(index)?.restore(
                    context,
                    owner,
                    &world,
                    (identity, goes_on),
                )?;
                first.get_or_insert(table);
                Ok(Restored {
                    observation,
                    pending: Some(thread),
                })
            })?;
        let is_connected = start.is_some_and(|start| start.is_connected);
        if endpoint.is_some() || is_connected {
            let table = first.ok_or(status::DENIED)?;
            let (index, rights) = self
                .processes
                .get(0)?
                .reconnect_slot()
                .ok_or(status::DENIED)?;
            let mut earmark = Endpoint::frames_for(1)
                .and_then(|frames| pool::earmark(context, world.arena(), frames).ok())
                .ok_or(status::NO_MEMORY)?;
            // The last step that can refuse, so a refusal leaves the endpoint where it was.
            let moved = match endpoint {
                Some(endpoint) => {
                    let from = Peer {
                        world: owner.node(),
                        endpoint,
                    };
                    channel::rehome(&mut earmark, &world, from)
                }
                // Nothing is at its other end: the log answers for the peer the recording had.
                None => channel::alone(&mut earmark, &world),
            }
            .ok_or(status::DEAD)?;
            if let Some(recording) = recording {
                recording.connect(moved, rights);
            }
            table.reconnect(context, index, moved);
        }
        *world.restored.lock_leaf() = Some(observations);
        for index in 0..count {
            let thread = world
                .restored
                .lock_leaf()
                .as_mut()
                .and_then(|set| set.slots.get_mut(index))
                .and_then(|slot| slot.0.as_mut())
                .and_then(|process| process.pending.take())
                .unwrap_or_else(|| panic!("a committed restore lost its prepared thread"));
            thread.dispatch(None);
        }
        Ok(identity)
    }
}

pub(crate) fn observation(
    owner: &World,
    node: NodeRef,
    index: u32,
) -> Result<Local<Observation>, u32> {
    let world = registry::hold(node).ok_or(status::DEAD)?;
    if world.path.nearest(0) != Some(owner.node()) {
        return Err(status::DENIED);
    }
    let local = world
        .restored
        .lock_leaf()
        .as_ref()
        .ok_or(status::DENIED)?
        .get(index)?
        .observation
        .local();
    owner
        .observations
        .acquire(local)
        .map_err(|_| status::DEAD)?;
    Ok(local)
}
