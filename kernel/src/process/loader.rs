use memory_object::Seal;
use native_abi::Rights;
use native_abi::address::LOADER;
use native_abi::bootstrap::{self, role};
use native_abi::limits::{MESSAGE_BYTES, MESSAGE_HANDLES};
use world_tree::NodeRef;
use wost::arch::current::paging::{AddressSpace, UserAccess};
use wost::mm::pool::{self as frames, Earmark};
use x86_paging::PAGE_SIZE;

use super::{Begin, ObservationRef, SpawnRefusal as Refusal, spawn};
use crate::arena::Local;
use crate::channel::{self, Endpoint, Moved, NONE_MOVED, Peer};
use crate::memory::{self, Kind, MemoryObject, Payer, SEALED_RIGHTS};
use crate::object::ObjectRef;
use crate::space::{Mapping, Space, Target, staged};
use crate::thread::ThreadContext;
use crate::world::{self, MemoryPool, World, registry};

// The loader keeps all its state on this stack.
const STACK_PAGES: u32 = 16;

const WORLD_RIGHTS: Rights = Rights::DUPLICATE
    .union(Rights::TRANSFER)
    .union(Rights::INSPECT)
    .union(Rights::SPAWN);

const QUOTA_RIGHTS: Rights = Rights::TRANSFER.union(Rights::MODIFY).union(Rights::WRITE);
const DIRECTORY_RIGHTS: Rights = Rights::TRANSFER
    .union(Rights::ENUMERATE)
    .union(Rights::TRAVERSE);
const CONSOLE_RIGHTS: Rights = Rights::DUPLICATE
    .union(Rights::TRANSFER)
    .union(Rights::WRITE);
const TRACE_RIGHTS: Rights = Rights::TRANSFER.union(Rights::READ);
const INPUT_RIGHTS: Rights = Rights::TRANSFER.union(Rights::READ);

// A boot module handed to the loader: an image role named by its argument.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Image<'bytes> {
    pub(crate) name: &'bytes [u8],
    pub(crate) bytes: &'bytes [u8],
}

// The loader, a flat image linked at `address::LOADER` and entered at its first byte, starts in
// the root world. Its bootstrap endpoint has no peer and holds one message, written here: an image
// role per module, sealed read-only and named by its argument, then the root world without `KILL`
// and the root's code quota.
pub(crate) fn spawn_loader(
    context: &mut ThreadContext,
    loader: &[u8],
    images: &[Image<'_>],
    store_grant: Option<crate::nvme::StoreGrant>,
    crash_log: Option<&[u8]>,
) -> Result<ObservationRef, Refusal> {
    let root = world::root().ok_or(Refusal::Dead)?;
    let world = registry::hold(root).ok_or(Refusal::Dead)?;
    let directory = crate::vfs::root();
    let console = crate::dev::console_available();
    let input = console && crate::input::available();
    let mut roles = [0u16; MESSAGE_HANDLES as usize];
    let mut arguments: [&[u8]; MESSAGE_HANDLES as usize] = [&[]; MESSAGE_HANDLES as usize];
    let mut sizes = [0u64; MESSAGE_HANDLES as usize];
    let console_slot = images.len() + 2 + usize::from(directory.is_some());
    let input_slot = console_slot + usize::from(console);
    let store_slot = input_slot + usize::from(input);
    let crash_slot = store_slot + usize::from(store_grant.is_some());
    let trace_slot = crash_slot + usize::from(crash_log.is_some());
    let count = trace_slot + 1;
    if count > roles.len() {
        return Err(Refusal::Limit);
    }
    for (at, image) in images.iter().enumerate() {
        roles[at] = role::IMAGE;
        arguments[at] = image.name;
        sizes[at] = image.bytes.len() as u64;
    }
    roles[images.len()] = role::WORLD;
    roles[images.len() + 1] = role::CODE_QUOTA;
    if directory.is_some() {
        roles[images.len() + 2] = role::ROOT_DIRECTORY;
    }
    if console {
        roles[console_slot] = role::CONSOLE;
    }
    if input {
        roles[input_slot] = role::INPUT;
    }
    if store_grant.is_some() {
        roles[store_slot] = role::IMAGE_STORE;
    }
    if crash_log.is_some() {
        roles[crash_slot] = role::CRASH_LOG;
    }
    roles[trace_slot] = role::TRACE;
    let mut message = [0u8; MESSAGE_BYTES as usize];
    let length = bootstrap::encode(
        &roles[..count],
        &arguments[..images.len()],
        &sizes[..images.len()],
        &mut message,
    )
    .ok_or(Refusal::Limit)?;
    let mut earmark = earmark(context, &world, loader, images, crash_log)?;
    let mut seat = None;
    let mut endpoint = None;
    let staged = stage(context, (root, &world), &mut earmark, loader, &mut seat).and_then(|top| {
        let lone = channel::alone(&mut earmark, &world).ok_or(Refusal::NoMemory)?;
        endpoint = Some(lone);
        let mut moved = NONE_MOVED;
        let contents = images
            .iter()
            .enumerate()
            .map(|(at, image)| (at, image.bytes))
            .chain(crash_log.map(|log| (crash_slot, log)));
        for (at, bytes) in contents {
            match sealed(context, &world, &mut earmark, bytes, None) {
                Ok(object) => moved[at] = Some((ObjectRef::Memory(object), SEALED_RIGHTS)),
                Err(refusal) => {
                    release_moved(&world, &mut moved);
                    return Err(refusal);
                }
            }
        }
        moved[images.len()] = Some((ObjectRef::World(root), WORLD_RIGHTS));
        moved[images.len() + 1] = Some((ObjectRef::CodeQuota(root), QUOTA_RIGHTS));
        if let Some(directory) = directory {
            moved[images.len() + 2] = Some((ObjectRef::Directory(directory), DIRECTORY_RIGHTS));
        }
        if console {
            moved[console_slot] = Some((ObjectRef::Console, CONSOLE_RIGHTS));
        }
        if input {
            if !crate::input::lease() {
                release_moved(&world, &mut moved);
                return Err(Refusal::Limit);
            }
            moved[input_slot] = Some((ObjectRef::Input, INPUT_RIGHTS));
        }
        if store_grant.is_some() {
            let rights = Rights::TRANSFER.union(Rights::READ);
            moved[store_slot] = Some((ObjectRef::ImageStore, rights));
        }
        moved[trace_slot] = Some((ObjectRef::Trace, TRACE_RIGHTS));
        if !channel::post_alone(&world, lone, &message[..length], &mut moved) {
            release_moved(&world, &mut moved);
            return Err(Refusal::Limit);
        }
        Ok(top)
    });
    let spawned = staged.and_then(|top| {
        let Some(lone) = endpoint else {
            return Err(Refusal::NoMemory);
        };
        let begin = Begin {
            entry: LOADER,
            stack: top,
            argument: 0,
            operand: if cfg!(feature = "block-bench") {
                native_abi::witness::behaviour::SUPERVISOR_BLOCK_BENCH
            } else if cfg!(feature = "nvme-bench") {
                native_abi::witness::behaviour::SUPERVISOR_NVME
            } else if cfg!(feature = "net-bench") {
                native_abi::witness::behaviour::SUPERVISOR_NET_BENCH
            } else if cfg!(feature = "e1000e-witness") {
                crate::info!("e1000e-witness: image marker v1");
                native_abi::witness::behaviour::SUPERVISOR_E1000E
            } else if cfg!(feature = "network-witness") {
                crate::info!("network-witness: image marker v1");
                native_abi::witness::behaviour::SUPERVISOR_NETWORK
            } else if cfg!(feature = "crash-probe") && crash_log.is_some() {
                native_abi::witness::behaviour::SUPERVISOR_CRASH_LOG
            } else {
                0
            },
        };
        let bootstrap = Peer {
            world: root,
            endpoint: lone,
        };
        let permit = world.mapping_read(context).ok_or(Refusal::Dead)?;
        spawn(
            context,
            (root, root),
            &permit,
            &mut seat,
            begin,
            (bootstrap, channel::RIGHTS),
        )
    });
    if spawned.is_err() {
        if let Some(lone) = endpoint {
            channel::release(&world, lone);
        }
        if let Some(mut space) = seat {
            space.clear(context, &world);
            if let Err(failure) = space.address().reclaim(None) {
                panic!("a refused loader space refused its table cleanup: {failure}");
            }
        }
    }
    spawned
}

// The loader's space, its image and its stack, the images, the crash log and the endpoint.
fn earmark(
    context: &mut ThreadContext,
    world: &World,
    loader: &[u8],
    images: &[Image<'_>],
    crash_log: Option<&[u8]>,
) -> Result<Earmark, Refusal> {
    let object = |bytes: usize| {
        let pages = u32::try_from(bytes.div_ceil(PAGE_SIZE as usize)).ok()?;
        MemoryPool::frames_for(1)?
            .checked_add(MemoryObject::frames_for(pages, 0)?)?
            .checked_add(u32::try_from(x86_paging::tables_for(u64::from(pages))).ok()?)
    };
    let frames = images
        .iter()
        .map(|image| image.bytes)
        .chain(crash_log)
        .try_fold(0u32, |sum, bytes| sum.checked_add(object(bytes.len())?))
        .and_then(|sum| sum.checked_add(object(loader.len())?))
        .and_then(|sum| sum.checked_add(object(STACK_PAGES as usize * PAGE_SIZE as usize)?))
        .and_then(|sum| sum.checked_add(Space::frames_for()))
        .and_then(|sum| sum.checked_add(AddressSpace::user_root_tables(staged::isolated())?))
        .and_then(|sum| sum.checked_add(Endpoint::frames_for(1)?))
        .ok_or(Refusal::NoMemory)?;
    frames::earmark(context, world.arena(), frames).map_err(|_| Refusal::NoMemory)
}

// The loader mapped whole at its link address and a stack below a guard page; the stack top.
fn stage(
    context: &mut ThreadContext,
    (root, world): (NodeRef, &World),
    earmark: &mut Earmark,
    loader: &[u8],
    seat: &mut Option<Space>,
) -> Result<u64, Refusal> {
    let address = if staged::isolated() {
        AddressSpace::for_user_isolated(earmark)
    } else {
        AddressSpace::for_user(earmark)
    }
    .map_err(|_| Refusal::NoMemory)?;
    let space = seat.insert(Space::new(address, world.placement_seed(), earmark));
    let pages = u64::from(pages_of(loader.len()).ok_or(Refusal::Denied)?);
    if !space.reserve_at(LOADER, pages) {
        return Err(Refusal::NoAddress);
    }
    let payer = Payer {
        world: root,
        quota: &world.code,
    };
    let image = sealed(context, world, earmark, loader, Some(payer))?;
    map(
        context,
        world,
        earmark,
        space,
        image,
        (LOADER, pages, UserAccess::Execute),
    )?;
    let stack = MemoryObject::new(earmark, Kind::Sealable, STACK_PAGES, 0);
    assert!(
        stack.acquire_writer().is_ok(),
        "a fresh stack object refused its writer"
    );
    let stack = world.memories.insert(earmark, || stack);
    let mapping = Mapping {
        access: UserAccess::Write,
        target: Target::Object {
            memory: stack,
            first: 0,
        },
    };
    let at = space
        .place(world, u64::from(STACK_PAGES), 1, mapping)
        .ok_or(Refusal::NoAddress)?;
    space
        .fill(context, world, earmark, at)
        .map_err(|_| Refusal::NoMemory)?;
    Ok(at + u64::from(STACK_PAGES) * PAGE_SIZE)
}

fn pages_of(bytes: usize) -> Option<u32> {
    u32::try_from(bytes.div_ceil(PAGE_SIZE as usize))
        .ok()
        .filter(|pages| *pages != 0)
}

// An object of the root world holding `bytes`, sealed read-only, or executable against `payer`.
fn sealed(
    context: &mut ThreadContext,
    world: &World,
    earmark: &mut Earmark,
    bytes: &[u8],
    payer: Option<Payer<'_>>,
) -> Result<Local<MemoryObject>, Refusal> {
    let pages = pages_of(bytes.len()).ok_or(Refusal::Denied)?;
    let object = MemoryObject::new(earmark, Kind::Sealable, pages, 0);
    let written = object.acquire_writer().is_ok() && object.write(0, bytes);
    assert!(written, "a fresh image object refused its contents");
    object.release_writer();
    let seal = if payer.is_some() {
        Seal::Execute
    } else {
        Seal::Read
    };
    object
        .seal(context, seal, payer)
        .map_err(|_| Refusal::NoQuota)?;
    Ok(world.memories.insert(earmark, || object))
}

// The record takes the object's reference; a refusal lets it go.
fn map(
    context: &mut ThreadContext,
    world: &World,
    earmark: &mut Earmark,
    space: &mut Space,
    memory: Local<MemoryObject>,
    (at, pages, access): (u64, u64, UserAccess),
) -> Result<(), Refusal> {
    let Some(object) = world.memories.hold(memory) else {
        panic!("an image object went before its record was made");
    };
    let mapping = Mapping {
        access,
        target: Target::Object { memory, first: 0 },
    };
    let mapped = space.map(context, &object, earmark, at, pages, mapping);
    drop(object);
    if mapped.is_err() {
        memory::release(world, memory);
        return Err(Refusal::NoAddress);
    }
    Ok(())
}

fn release_moved(world: &World, moved: &mut Moved) {
    for (object, _) in moved.iter_mut().filter_map(Option::take) {
        object.release(world);
    }
}
