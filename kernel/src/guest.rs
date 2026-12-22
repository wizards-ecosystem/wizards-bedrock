use core::sync::atomic::{AtomicBool, Ordering};

use native_abi::Rights;
use native_abi::guest::{COPY_BYTES, Exit, MAX_DEVICE_RAM, MAX_RAM, Resume};
use native_abi::ring::status;
use wost::arch::current::cpu::CounterAccess;
use wost::arch::current::usercopy::{self, UserCopyError};
use wost::arch::current::vmx::{self, Clock, Counter, GuestImage, RunRefusal, Start};
use wost::mm::pool::{self, Earmark};
use wost::sync::ThreadLock;
use x86_paging::PAGE_SIZE;

use crate::arena::{Local, Pool};
use crate::handle::HandleError;
use crate::object::{ObjectRef, ObjectType};
use crate::process::{Process, ProcessRef};
use crate::thread::ThreadContext;
use crate::world::{World, registry};
use crate::{passthrough, rank, time};

pub(crate) const RIGHTS: Rights = ObjectType::Guest.per_type_rights();

type GuestPool = Pool<Guest, 1>;

#[derive(Debug)]
pub(crate) struct Guests {
    pool: GuestPool,
    claimed: AtomicBool,
}

// Held by the one call that uses the guest; every other call answers `BUSY`.
#[derive(Debug)]
pub(crate) struct Guest(ThreadLock<rank::Device, vmx::Guest>);

impl Guests {
    pub(crate) const fn new() -> Self {
        Self {
            pool: Pool::new(),
            claimed: AtomicBool::new(false),
        }
    }

    pub(crate) fn close(&self) {
        self.pool.close();
    }
}

const fn refused(refusal: vmx::Refusal) -> u32 {
    match refusal {
        vmx::Refusal::Unsupported(_) => status::UNAVAILABLE,
        vmx::Refusal::NoMemory => status::NO_MEMORY,
        vmx::Refusal::OutsideRam => status::BAD_BUFFER,
        vmx::Refusal::HasDevice => status::DENIED,
    }
}

fn insert(
    context: &mut ThreadContext,
    world: &World,
    frames: u32,
    make: impl FnOnce(&mut Earmark) -> Result<vmx::Guest, vmx::Refusal>,
) -> Result<Local<Guest>, u32> {
    vmx::supported().map_err(refused)?;
    let guests = &world.guests;
    if guests.claimed.swap(true, Ordering::AcqRel) {
        return Err(status::LIMIT);
    }
    let made = GuestPool::frames_for(1)
        .and_then(|slot| slot.checked_add(frames))
        .ok_or(status::NO_MEMORY)
        .and_then(|frames| {
            pool::earmark(context, world.arena(), frames).map_err(|_| status::NO_MEMORY)
        })
        .and_then(|mut earmark| {
            let guest = make(&mut earmark).map_err(refused)?;
            Ok(guests
                .pool
                .insert(&mut earmark, || Guest(ThreadLock::new(guest))))
        });
    if made.is_err() {
        guests.claimed.store(false, Ordering::Release);
    }
    made
}

pub(crate) fn create(
    context: &mut ThreadContext,
    world: &World,
    bytes: u64,
) -> Result<Local<Guest>, u32> {
    if bytes == 0 || !bytes.is_multiple_of(PAGE_SIZE) {
        return Err(status::DENIED);
    }
    if bytes > MAX_RAM {
        return Err(status::LIMIT);
    }
    insert(context, world, vmx::Guest::FRAMES, |earmark| {
        vmx::Guest::new(earmark, bytes)
    })
}

pub(crate) fn restore(
    context: &mut ThreadContext,
    world: &World,
    image: &GuestImage,
) -> Result<Local<Guest>, u32> {
    let colours = world.colours();
    insert(context, world, image.frames_for(colours), |earmark| {
        vmx::Guest::restore(earmark, image, colours)
    })
}

pub(crate) fn freeze(
    context: &mut ThreadContext,
    owner: &World,
    from: &World,
    local: Local<Guest>,
) -> Result<GuestImage, u32> {
    with_guest(from, local, |guest| {
        if !guest.is_started() {
            return Err(status::BUSY);
        }
        guest.freeze(context, owner.arena()).map_err(refused)
    })
}

// The last reference frees the guest here, outside the pool's lock, before another may be made.
pub(crate) fn release(world: &World, local: Local<Guest>) {
    match world.guests.pool.destroy(local) {
        Ok(Some(last)) => {
            passthrough::detach(&mut last.0.lock());
            drop(last);
            world.guests.claimed.store(false, Ordering::Release);
        }
        Ok(None) => {}
        Err(reason) => panic!("a guest lost its counted reference: {reason}"),
    }
}

// The call's own reference: a close by another thread frees the guest only after its last user.
fn with_guest<R>(
    world: &World,
    local: Local<Guest>,
    operate: impl FnOnce(&mut vmx::Guest) -> Result<R, u32>,
) -> Result<R, u32> {
    let guests = &world.guests.pool;
    guests.acquire(local).map_err(|_| status::BAD_HANDLE)?;
    let result = guests.hold(local).ok_or(status::DEAD).and_then(|guest| {
        let mut guest = guest.0.try_lock().ok_or(status::BUSY)?;
        operate(&mut guest)
    });
    release(world, local);
    result
}

fn resolve(
    context: &mut ThreadContext,
    process: &Process,
    handle: u64,
    wanted: Rights,
) -> Result<Local<Guest>, u32> {
    let (_, table) = process.objects().table.hold().ok_or(status::DEAD)?;
    match table.resolve(context, handle) {
        Ok((ObjectRef::Guest(local), held)) if held.contains(wanted) => Ok(local),
        Ok(_) => Err(status::DENIED),
        Err(HandleError::Gone) => Err(status::DEAD),
        Err(_) => Err(status::BAD_HANDLE),
    }
}

pub(crate) fn start(
    context: &mut ThreadContext,
    here: ProcessRef,
    handle: u64,
    start: Start,
) -> Result<u64, u32> {
    let (world, process) = here.hold().ok_or(status::DEAD)?;
    let local = resolve(context, &process, handle, Rights::EXECUTE)?;
    with_guest(&world, local, |guest| {
        if !guest.start(start) {
            return Err(status::BUSY);
        }
        Ok(0)
    })
}

pub(crate) fn run(
    context: &mut ThreadContext,
    here: ProcessRef,
    handle: u64,
    resume: u64,
    deadline: u64,
) -> Result<u64, u32> {
    let (world, process) = here.hold().ok_or(status::DEAD)?;
    if !time::is_calibrated() {
        return Err(status::UNAVAILABLE);
    }
    let clock = registry::clock(here.world()).ok_or(status::DEAD)?;
    let served = || time::counter_ticks(clock.now_ns());
    let clock = Clock {
        hz: time::counter_hz(),
        counter: match world.counter() {
            CounterAccess::Raw => {
                // A restored world's time may have begun before the host's.
                let elapsed = time::counter_ticks(clock.to_world_ns(0));
                Counter::Offset(elapsed.wrapping_sub(time::counter_at(clock.to_host_ns(0))))
            }
            CounterAccess::Trapped => Counter::Served(&served),
        },
        deadline: if deadline == u64::MAX {
            u64::MAX
        } else {
            time::counter_at(clock.to_host_ns(deadline))
        },
    };
    let local = resolve(context, &process, handle, Rights::EXECUTE)?;
    with_guest(&world, local, |guest| {
        let owns_device = guest.has_device();
        guest
            .run(
                context,
                Resume::decode(resume),
                clock,
                &mut || !here.is_dying(),
                &|| owns_device && passthrough::take_message(),
            )
            .map(Exit::encode)
            .map_err(|refusal| match refusal {
                RunRefusal::NotStarted | RunRefusal::BadResume => status::DENIED,
                RunRefusal::Stopped => status::DEAD,
            })
    })
}

const POPULATE_CHUNK: u64 = 2 << 20;

pub(crate) fn attach(
    context: &mut ThreadContext,
    here: ProcessRef,
    handle: u64,
    generation: u64,
    into: u64,
) -> Result<u64, u32> {
    let (world, process) = here.hold().ok_or(status::DEAD)?;
    let local = resolve(context, &process, handle, Rights::EXECUTE)?;
    let facts = with_guest(&world, local, |guest| {
        if guest.is_started() || guest.has_device() {
            return Err(status::BUSY);
        }
        if guest.bytes() > MAX_DEVICE_RAM {
            return Err(status::LIMIT);
        }
        if !passthrough::is_granted(here.world(), generation) {
            return Err(status::DENIED);
        }
        for from in (0..guest.bytes()).step_by(POPULATE_CHUNK as usize) {
            if here.is_dying() {
                return Err(status::DEAD);
            }
            let bytes = POPULATE_CHUNK.min(guest.bytes() - from);
            guest.populate(context, from, bytes).map_err(refused)?;
        }
        passthrough::attach(
            context,
            here.world(),
            process.objects().ring,
            generation,
            guest,
        )
    })?;
    copy_out(context, &process, into, &facts.encode())
}

fn transfer_length(length: u64) -> Result<usize, u32> {
    usize::try_from(length)
        .ok()
        .filter(|length| *length <= COPY_BYTES)
        .ok_or(status::LIMIT)
}

pub(crate) fn read(
    context: &mut ThreadContext,
    here: ProcessRef,
    handle: u64,
    at: u64,
    (into, length): (u64, u64),
) -> Result<u64, u32> {
    let (world, process) = here.hold().ok_or(status::DEAD)?;
    let mut bytes = [0; COPY_BYTES];
    let bytes = &mut bytes[..transfer_length(length)?];
    let local = resolve(context, &process, handle, Rights::READ)?;
    with_guest(&world, local, |guest| {
        guest.read(at, bytes).map_err(refused)
    })?;
    copy_out(context, &process, into, bytes)
}

fn copy_out(
    context: &mut ThreadContext,
    process: &Process,
    into: u64,
    bytes: &[u8],
) -> Result<u64, u32> {
    loop {
        match usercopy::copy_to_user(into, bytes) {
            Ok(()) => return Ok(0),
            // A clone's page stays read-only until its first write copies it.
            Err(UserCopyError::ReadOnly(page)) if process.write_private(context, page) => {}
            Err(_) => return Err(status::BAD_BUFFER),
        }
    }
}

pub(crate) fn write(
    context: &mut ThreadContext,
    here: ProcessRef,
    handle: u64,
    at: u64,
    (from, length): (u64, u64),
) -> Result<u64, u32> {
    let (world, process) = here.hold().ok_or(status::DEAD)?;
    let mut bytes = [0; COPY_BYTES];
    let bytes = &mut bytes[..transfer_length(length)?];
    usercopy::copy_from_user(from, bytes).map_err(|_| status::BAD_BUFFER)?;
    let local = resolve(context, &process, handle, Rights::WRITE)?;
    with_guest(&world, local, |guest| {
        guest.write(context, at, bytes).map_err(refused)
    })?;
    Ok(0)
}
