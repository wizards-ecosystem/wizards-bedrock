use core::ops::Deref;

use memory_object::{ObjectState, Seal, StateRefusal};
use native_abi::Rights;
use native_abi::limits::MAPPERS;
use native_abi::ring::{Completion, Submission, flags, status};
use world_tree::{NodeRef, WorldState};
use wost::arch::current::paging::{MapError, UserAccess};
use wost::mm::pool::{self, Earmark};
use wost::mm::slab::Hold;
use x86_paging::PAGE_SIZE;

use super::{Process, Queue, answer, refuse, unresolved};
use crate::arena::Local;
use crate::memory::{ClaimRefusal, Foreign, Kind, MemoryObject, Payer, SEALED_RIGHTS, SealRefusal};
use crate::object::ObjectRef;
use crate::policy::{self, Allowed, Derivation, Site};
use crate::process::ProcessRef;
use crate::space::{self, Absent, MapRefusal, Mapping, Space, Staged, Target, UnmapRefusal};
use crate::thread::{self, ThreadContext};
use crate::world::{MemoryPool, World, registry};

// The largest run of a copy held on the stack at once.
const COPY_CHUNK: usize = 512;

pub(super) fn create(process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let (kind, dma) = match submission.flags {
        0 => (Kind::Sealable, None),
        flags::SHAREABLE => (Kind::Shareable, None),
        flags::NVME_QUEUE
            if crate::world::root() == Some(process.here.world)
                && submission.argument == nvme::READ_BATCH as u64 =>
        {
            (Kind::Shareable, Some(false))
        }
        flags::E1000E_QUEUE if crate::world::root() == Some(process.here.world) => {
            match crate::e1000e::queue_memory(submission.argument) {
                Ok(writable) => (Kind::Shareable, Some(writable)),
                Err(code) => return refuse(token, code),
            }
        }
        flags::BLOCK_QUEUE | flags::NETWORK_QUEUE
            if crate::world::root() == Some(process.here.world) =>
        {
            use crate::virtio_pci::driver::{BLOCK, NETWORK};
            let service = if submission.flags == flags::BLOCK_QUEUE {
                &BLOCK
            } else {
                &NETWORK
            };
            let writable = match service.queue_memory(submission.argument) {
                Ok(writable) => writable,
                Err(code) => return refuse(token, code),
            };
            (Kind::Shareable, Some(writable))
        }
        _ => return refuse(token, status::DENIED),
    };
    let Some(pages) = u32::try_from(submission.argument)
        .ok()
        .filter(|pages| *pages != 0)
    else {
        return refuse(token, status::DENIED);
    };
    // Only a shareable object reaches another world, so only it has slots to map it there.
    let mappers = match u32::try_from(submission.second) {
        Ok(0) => 0,
        _ if kind == Kind::Sealable => return refuse(token, status::DENIED),
        Ok(mappers) if mappers <= MAPPERS => mappers,
        _ => return refuse(token, status::LIMIT),
    };
    let control = submission.flags == flags::NETWORK_QUEUE && pages as usize > virtio::net::PAGES;
    let contents = if dma.is_some() {
        MemoryObject::dma_frames_for(pages, mappers, control)
    } else {
        MemoryObject::frames_for(pages, mappers)
    };
    let Some(frames) = MemoryPool::frames_for(1)
        .zip(contents)
        .and_then(|(record, contents)| record.checked_add(contents))
    else {
        return refuse(token, status::NO_MEMORY);
    };
    let Ok(reservation) = process.table_ref.reserve_slot() else {
        return refuse(token, status::NO_HANDLE_SLOT);
    };
    let Ok(mut earmark) = pool::earmark(process.context, process.world.arena(), frames) else {
        return refuse(token, status::NO_MEMORY);
    };
    let object = if dma.is_some() {
        MemoryObject::new_dma(&mut earmark, pages, mappers, control)
    } else {
        MemoryObject::new(&mut earmark, kind, pages, mappers)
    };
    let object = ObjectRef::Memory(process.world.memories.insert(&mut earmark, || object));
    drop(earmark);
    let rights = kind.rights();
    match reservation.install(process.context, object, Allowed::minted(rights)) {
        Ok(handle) => Completion {
            extra: u64::from(dma == Some(true)),
            ..answer(token, handle)
        },
        Err(_) => {
            object.release(process.world);
            refuse(token, status::BAD_HANDLE)
        }
    }
}

// Through a bounce buffer, so the two objects' locks are never held together.
pub(super) fn copy(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let target_local = match resolve(&mut process, submission.handle, Rights::WRITE) {
        Ok(target) => target,
        Err(status) => return refuse(token, status),
    };
    let source = match resolve(&mut process, submission.second, Rights::READ) {
        Ok(source) => source,
        Err(status) => return refuse(token, status),
    };
    let same_object = target_local == source;
    let (Some(target), Some(source)) = (
        Held::take(process.world, target_local),
        Held::take(process.world, source),
    ) else {
        return refuse(token, status::BAD_HANDLE);
    };
    let len = submission.length as usize;
    let (into, from) = (submission.offset, submission.argument);
    let in_range = |object: &MemoryObject, at: u64| {
        at.checked_add(len as u64)
            .is_some_and(|end| end <= object.bytes())
    };
    if !in_range(&target, into) || !in_range(&source, from) {
        return refuse(token, status::BAD_BUFFER);
    }
    let Some(reader) = process.world.mapping_read(process.context) else {
        return refuse(token, status::DEAD);
    };
    match target.acquire_writer() {
        Ok(()) => {}
        Err(StateRefusal::Saturated) => return refuse(token, status::BUSY),
        Err(_) => return refuse(token, status::DENIED),
    }
    let writer = if target.has_deferred_copy() {
        drop(reader);
        let Some(permit) = process.world.mapping_write(process.context) else {
            target.release_writer();
            return refuse(token, status::DEAD);
        };
        if let Err(reason) =
            crate::memory::promote_cow(process.context, process.world, &permit, target_local)
        {
            target.release_writer();
            return refuse(token, reason);
        }
        Some(permit)
    } else {
        None
    };
    let backward = same_object && into > from && into < from + len as u64;
    let mut chunk = [0u8; COPY_CHUNK];
    let mut done = 0;
    while done < len {
        let count = COPY_CHUNK.min(len - done);
        let offset = if backward { len - done - count } else { done } as u64;
        let run = &mut chunk[..count];
        assert!(
            source.read(from + offset, run) && target.write(into + offset, run),
            "a copy inside both objects' bounds was refused"
        );
        done += count;
    }
    target.release_writer();
    drop(writer);
    answer(token, 0)
}

// A shareable object of the caller's world becomes buffer `argument`, holding a strong reference
// and a writer until the process ends; an index already registered answers `BUSY`.
pub(super) fn register(
    queue: &Queue,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Completion {
    let token = submission.token;
    if !(1..u64::from(native_abi::limits::BUFFERS)).contains(&submission.argument) {
        return refuse(token, status::BAD_BUFFER);
    }
    let local = match resolve(
        &mut process,
        submission.handle,
        Rights::READ.union(Rights::WRITE),
    ) {
        Ok(local) => local,
        Err(status) => return refuse(token, status),
    };
    if let Err(code) = pin(process.world, local, Kind::Shareable) {
        return refuse(token, code);
    }
    if !queue.register(submission.argument, local) {
        crate::memory::unpin(process.world, local);
        return refuse(token, status::BUSY);
    }
    answer(token, 0)
}

// A strong reference and a writer, so neither a close nor a seal ends an object the kernel writes
// after this operation; `memory::unpin` gives both back.
pub(super) fn pin(world: &World, local: Local<MemoryObject>, kind: Kind) -> Result<(), u32> {
    let object = Held::take(world, local).ok_or(status::BAD_HANDLE)?;
    if object.kind() != kind {
        return Err(status::DENIED);
    }
    match object.acquire_writer() {
        Ok(()) => {}
        Err(StateRefusal::Saturated) => return Err(status::BUSY),
        Err(_) => return Err(status::DENIED),
    }
    if !ObjectRef::Memory(local).acquire(world) {
        object.release_writer();
        return Err(status::BAD_HANDLE);
    }
    Ok(())
}

// Only the quota of the caller's own world, so everything charged to a quota ends before its world.
pub(super) fn code_quota(
    process: &mut Process<'_, '_>,
    handle: u64,
    rights: Rights,
) -> Result<NodeRef, u32> {
    match process.table.resolve(process.context, handle) {
        Ok((ObjectRef::CodeQuota(node), held))
            if held.contains(rights) && node == process.here.world =>
        {
            Ok(node)
        }
        Ok(_) => Err(status::DENIED),
        Err(error) => Err(unresolved(error)),
    }
}

// The object's single handle becomes one new handle without `WRITE`; a refusal leaves both alone.
// An execute seal is charged to the code quota `second` names.
pub(super) fn seal(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let (kind, rights) = match (submission.flags, submission.second) {
        (flags::SEAL_READ, 0) => (Seal::Read, SEALED_RIGHTS),
        (flags::SEAL_EXECUTE, quota) if quota != 0 => {
            (Seal::Execute, SEALED_RIGHTS.union(Rights::EXECUTE))
        }
        _ => return refuse(token, status::DENIED),
    };
    let quota = match kind {
        Seal::Read => None,
        Seal::Execute => match code_quota(&mut process, submission.second, Rights::MODIFY) {
            Ok(node) => match registry::hold(node) {
                Some(world) => Some((node, world)),
                None => return refuse(token, status::DEAD),
            },
            Err(code) => return refuse(token, code),
        },
    };
    let (local, held) = match resolve_held(&mut process, submission.handle, Rights::WRITE) {
        Ok(resolved) => resolved,
        Err(status) => return refuse(token, status),
    };
    let derivation = Derivation {
        site: Site::Seal,
        object: ObjectRef::Memory(local),
        held,
        asked: rights,
        from: process.here.world,
    };
    let Some(allowed) = policy::derive(process.world, derivation) else {
        return refuse(token, status::DENIED);
    };
    let Some(object) = Held::take(process.world, local) else {
        return refuse(token, status::BAD_HANDLE);
    };
    if object.kind() != Kind::Sealable || !process.table.renewable(submission.handle) {
        return refuse(token, status::DENIED);
    }
    let payer = quota.as_ref().map(|(node, world)| Payer {
        world: *node,
        quota: &world.code,
    });
    let Some(reader) = process.world.mapping_read(process.context) else {
        return refuse(token, status::DEAD);
    };
    let sealed = if object.has_deferred_copy() {
        drop(reader);
        let Some(permit) = process.world.mapping_write(process.context) else {
            return refuse(token, status::DEAD);
        };
        if let Some(payer) = payer
            && payer.quota.debit(object.pages()).is_err()
        {
            return refuse(token, status::NO_QUOTA);
        }
        if let Err(reason) = object.can_seal(kind) {
            if let Some(payer) = payer {
                payer.quota.credit(object.pages());
            }
            return refuse(
                token,
                if reason == StateRefusal::Busy {
                    status::BUSY
                } else {
                    status::DENIED
                },
            );
        }
        if let Err(reason) =
            crate::memory::promote_cow(process.context, process.world, &permit, local)
        {
            if let Some(payer) = payer {
                payer.quota.credit(object.pages());
            }
            return refuse(token, reason);
        }
        let result = object.seal_charged(process.context, payer.map(|payer| payer.world));
        if result.is_err()
            && let Some(payer) = payer
        {
            payer.quota.credit(object.pages());
        }
        drop(permit);
        result.map_err(SealRefusal::State)
    } else {
        let result = object.seal(process.context, kind, payer);
        drop(reader);
        result
    };
    match sealed {
        Ok(()) => {}
        Err(SealRefusal::State(StateRefusal::Busy)) => return refuse(token, status::BUSY),
        Err(SealRefusal::NoQuota) => return refuse(token, status::NO_QUOTA),
        Err(SealRefusal::State(_)) => return refuse(token, status::DENIED),
    }
    drop(object);
    drop(quota);
    // A close racing the seal took the handle first: the object it named is sealed and gone.
    match process.table.replace(
        process.context,
        submission.handle,
        ObjectRef::Memory(local),
        allowed,
    ) {
        Ok(handle) => answer(token, handle),
        Err(_) => refuse(token, status::BAD_HANDLE),
    }
}

#[derive(Clone, Copy, Debug)]
struct Placement {
    access: UserAccess,
    at: u64,
    offset: u64,
    pages: u64,
}

// Rights first, then the object's state, then the address; each refusal changes nothing.
pub(super) fn map(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let (access, wanted) = match submission.flags {
        0 | flags::MAP_PRIVATE_WRITE => (UserAccess::Read, Rights::NONE),
        flags::MAP_WRITE => (UserAccess::Write, Rights::WRITE),
        flags::MAP_EXECUTE => (UserAccess::Execute, Rights::EXECUTE),
        _ => return refuse(token, status::DENIED),
    };
    let named = match named_space(&mut process, submission.handle) {
        Ok(named) => named,
        Err(status) => return refuse(token, status),
    };
    let wanted = wanted.union(Rights::MAP).union(Rights::READ);
    let (object, rights) = match process.table.resolve(process.context, submission.second) {
        Ok(resolved) => resolved,
        Err(error) => return refuse(token, unresolved(error)),
    };
    if !matches!(object, ObjectRef::Memory(_) | ObjectRef::ForeignMemory(_))
        || !rights.contains(wanted)
    {
        return refuse(token, status::DENIED);
    }
    let placement = Placement {
        access,
        at: submission.argument,
        offset: submission.offset,
        pages: u64::from(submission.length),
    };
    if placement.pages == 0
        || !placement.at.is_multiple_of(PAGE_SIZE)
        || !placement.offset.is_multiple_of(PAGE_SIZE)
    {
        return refuse(token, status::DENIED);
    }
    let mapped = match (submission.flags, object, named) {
        (flags::MAP_PRIVATE_WRITE, ObjectRef::Memory(local), NamedSpace::Staged(_)) => {
            stage_private(&mut process, named, local, placement)
        }
        (flags::MAP_PRIVATE_WRITE, _, _) => Err(status::DENIED),
        (_, ObjectRef::Memory(local), named) => map_own(&mut process, named, local, placement),
        (_, ObjectRef::ForeignMemory(foreign), NamedSpace::Own) => {
            map_foreign(&mut process, foreign, placement)
        }
        _ => Err(status::DENIED),
    };
    match mapped {
        Ok(()) => answer(token, placement.at),
        Err(status) => refuse(token, status),
    }
}

fn stage_private(
    process: &mut Process<'_, '_>,
    named: NamedSpace,
    local: Local<MemoryObject>,
    placement: Placement,
) -> Result<(), u32> {
    if placement.offset != 0 || placement.pages != 1 {
        return Err(status::BAD_BUFFER);
    }
    let world = process.world;
    let object = Held::take(world, local).ok_or(status::BAD_HANDLE)?;
    if object.initializer(process.context, |_| ()).is_none() {
        return Err(status::DENIED);
    }
    let reference = ObjectRef::Memory(local);
    if !reference.acquire(world) {
        return Err(status::BAD_HANDLE);
    }
    let mapped = with_named(process, named, |_, space| {
        space.stage_private(placement.at, local)
    })
    .and_then(|mapped| mapped.map_err(refused));
    if mapped.is_err() {
        reference.release(world);
    }
    mapped
}

// The object's first page and the tables the range needs, and its writer for a writable map; a
// refusal changes nothing.
fn prepare(
    process: &mut Process<'_, '_>,
    object: &MemoryObject,
    placement: Placement,
) -> Result<(u32, Earmark), u32> {
    let Some(first) = u32::try_from(placement.offset / PAGE_SIZE)
        .ok()
        .filter(|first| {
            placement
                .pages
                .checked_add(u64::from(*first))
                .is_some_and(|end| end * PAGE_SIZE <= object.bytes())
        })
    else {
        return Err(status::BAD_BUFFER);
    };
    let Some(tables) = u32::try_from(x86_paging::tables_for(placement.pages))
        .ok()
        .and_then(|frames| pool::earmark(process.context, process.world.arena(), frames).ok())
    else {
        return Err(status::NO_MEMORY);
    };
    if placement.access == UserAccess::Execute && object.state() != ObjectState::SealedExec {
        return Err(status::DENIED);
    }
    if placement.access == UserAccess::Write {
        match object.acquire_writer() {
            Ok(()) => {}
            Err(StateRefusal::Saturated) => return Err(status::BUSY),
            Err(_) => return Err(status::DENIED),
        }
    }
    Ok((first, tables))
}

fn refused(refusal: MapRefusal) -> u32 {
    match refusal {
        MapRefusal::Full => status::LIMIT,
        MapRefusal::Frames(MapError::OutOfMemory) => status::NO_MEMORY,
        MapRefusal::Taken | MapRefusal::Frames(_) => status::NO_ADDRESS,
    }
}

// The record holds a strong reference of its own; `object` keeps one through the operation, so a
// refusal's release is never the last.
fn map_own(
    process: &mut Process<'_, '_>,
    named: NamedSpace,
    local: Local<MemoryObject>,
    placement: Placement,
) -> Result<(), u32> {
    let object = Held::take(process.world, local).ok_or(status::BAD_HANDLE)?;
    let (first, mut tables) = prepare(process, &object, placement)?;
    let mapping = Mapping {
        access: placement.access,
        target: Target::Object {
            memory: local,
            first,
        },
    };
    let world = process.world;
    let held = ObjectRef::Memory(local).acquire(world);
    let mapped = if held {
        with_named(process, named, |context, space| {
            space.map(
                context,
                &object,
                &mut tables,
                placement.at,
                placement.pages,
                mapping,
            )
        })
        .and_then(|mapped| mapped.map_err(refused))
    } else {
        Err(status::BAD_HANDLE)
    };
    if mapped.is_err() {
        if placement.access == UserAccess::Write {
            object.release_writer();
        }
        if held {
            ObjectRef::Memory(local).release(world);
        }
    }
    mapped
}

// Under the caller's space: a slot of the owner's is claimed, the pages mapped, then the slot
// committed. An owner that revokes the slot meanwhile leaves it to this operation, which takes the
// record down before the space goes back.
fn map_foreign(
    process: &mut Process<'_, '_>,
    foreign: Foreign,
    placement: Placement,
) -> Result<(), u32> {
    let object = foreign
        .reach_referenced()
        .filter(|_| registry::state(foreign.world) == Some(WorldState::Live))
        .ok_or(status::DEAD)?;
    let (first, mut tables) = prepare(process, &object, placement)?;
    let context = &mut *process.context;
    let permit = process.world.mapping_read(context).ok_or(status::DEAD)?;
    let mapped = thread::current_process()
        .and_then(|mapper| Some((mapper, mapper.hold()?.1)))
        .ok_or(status::BAD_HANDLE)
        .and_then(|(mapper, caller)| {
            caller
                .with_space(context, &permit, |context, space| {
                    let claim = object.claim(mapper).map_err(|refusal| match refusal {
                        ClaimRefusal::Closed => status::DEAD,
                        ClaimRefusal::Denied => status::DENIED,
                        ClaimRefusal::Full => status::LIMIT,
                    })?;
                    let mapping = Mapping {
                        access: placement.access,
                        target: Target::Foreign {
                            object: foreign,
                            first,
                            claim,
                        },
                    };
                    let at = placement.at;
                    if let Err(refusal) =
                        space.map(context, &object, &mut tables, at, placement.pages, mapping)
                    {
                        object.vacate(claim);
                        return Err(refused(refusal));
                    }
                    if object.commit(claim) {
                        return Ok(());
                    }
                    let withdrawn = space.withdraw(context, &object, foreign, claim, at);
                    assert!(
                        withdrawn.is_some(),
                        "a mapping vanished under its own space"
                    );
                    object.vacate(claim);
                    Err(status::DEAD)
                })
                .ok_or(status::BUSY)?
        });
    if mapped.is_err() && placement.access == UserAccess::Write {
        object.release_writer();
    }
    mapped
}

// Whole records only; it answers after the flush that removed the last translation.
pub(super) fn unmap(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let named = match named_space(&mut process, submission.handle) {
        Ok(named) => named,
        Err(status) => return refuse(token, status),
    };
    let (at, pages) = (submission.argument, u64::from(submission.length));
    if pages == 0 || !at.is_multiple_of(PAGE_SIZE) {
        return refuse(token, status::DENIED);
    }
    let world = process.world;
    match with_named(&mut process, named, |context, space| {
        space.unmap(context, world, at, pages)
    }) {
        Ok(Ok(())) => answer(token, 0),
        Ok(Err(UnmapRefusal::NotFound)) => refuse(token, status::NOT_FOUND),
        Ok(Err(UnmapRefusal::NotAnObject)) => refuse(token, status::DENIED),
        Err(status) => refuse(token, status),
    }
}

// An empty staged space in the caller's world, for a process the caller will spawn.
pub(super) fn create_space(process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let Ok(reservation) = process.table_ref.reserve_slot() else {
        return refuse(token, status::NO_HANDLE_SLOT);
    };
    let Ok(staged) = space::staged::create(process.context, process.world) else {
        return refuse(token, status::NO_MEMORY);
    };
    let object = ObjectRef::Space(staged);
    match reservation.install(process.context, object, Allowed::minted(SPACE_RIGHTS)) {
        Ok(handle) => answer(token, handle),
        Err(_) => {
            object.release(process.world);
            refuse(token, status::BAD_HANDLE)
        }
    }
}

const SPACE_RIGHTS: Rights = Rights::TRANSFER.union(Rights::MAP);

pub(super) fn reserve(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let named = match named_space(&mut process, submission.handle) {
        Ok(named) => named,
        Err(status) => return refuse(token, status),
    };
    let (Ok(align), pages) = (u8::try_from(submission.flags), submission.argument) else {
        return refuse(token, status::DENIED);
    };
    if pages == 0
        || u64::from(align) > flags::RESERVE_ALIGNMENT
        || (submission.offset != 0 && (align != 0 || !submission.offset.is_multiple_of(PAGE_SIZE)))
    {
        return refuse(token, status::DENIED);
    }
    match with_named(&mut process, named, |_, space| match submission.offset {
        0 => space.reserve(pages, align),
        at => space.reserve_at(at, pages).then_some(at),
    }) {
        Ok(Some(at)) => answer(token, at),
        Ok(None) => refuse(token, status::NO_ADDRESS),
        Err(status) => refuse(token, status),
    }
}

#[derive(Clone, Copy, Debug)]
enum NamedSpace {
    Own,
    Staged(Local<Staged>),
}

// Handle 0 names the caller's own space.
fn named_space(process: &mut Process<'_, '_>, handle: u64) -> Result<NamedSpace, u32> {
    if handle == 0 {
        return Ok(NamedSpace::Own);
    }
    match process.table.resolve(process.context, handle) {
        Ok((ObjectRef::Space(staged), rights)) if rights.contains(Rights::MAP) => {
            Ok(NamedSpace::Staged(staged))
        }
        Ok(_) => Err(status::DENIED),
        Err(error) => Err(unresolved(error)),
    }
}

// The space for one operation; a staged one under a reference of the operation's own, so a close
// racing it leaves the last release here.
fn with_named<R>(
    process: &mut Process<'_, '_>,
    named: NamedSpace,
    operate: impl FnOnce(&mut ThreadContext, &mut Space) -> R,
) -> Result<R, u32> {
    let (context, world) = (&mut *process.context, process.world);
    let permit = world.mapping_read(context).ok_or(status::DEAD)?;
    match named {
        NamedSpace::Own => {
            let (_, caller) = thread::current_process()
                .and_then(ProcessRef::hold)
                .ok_or(status::BAD_HANDLE)?;
            caller
                .with_space(context, &permit, operate)
                .ok_or(status::BUSY)
        }
        NamedSpace::Staged(local) => {
            world
                .staged
                .acquire(local)
                .map_err(|_| status::BAD_HANDLE)?;
            let done = world
                .staged
                .hold(local)
                .ok_or(status::BAD_HANDLE)
                .and_then(|staged| {
                    staged
                        .with_space(context, &permit, operate)
                        .map_err(|absent| match absent {
                            Absent::Busy => status::BUSY,
                            Absent::Gone => status::DEAD,
                        })
                });
            space::staged::release(world, local);
            done
        }
    }
}

pub(super) fn resolve(
    process: &mut Process<'_, '_>,
    handle: u64,
    wanted: Rights,
) -> Result<Local<MemoryObject>, u32> {
    resolve_held(process, handle, wanted).map(|(local, _)| local)
}

fn resolve_held(
    process: &mut Process<'_, '_>,
    handle: u64,
    wanted: Rights,
) -> Result<(Local<MemoryObject>, Rights), u32> {
    let (object, rights) = process
        .table
        .resolve(process.context, handle)
        .map_err(unresolved)?;
    let ObjectRef::Memory(local) = object else {
        return Err(status::DENIED);
    };
    if !rights.contains(wanted) {
        return Err(status::DENIED);
    }
    Ok((local, rights))
}

// A strong reference for the operation's length, so a close racing it leaves the last release here.
pub(super) struct Held<'world> {
    world: &'world World,
    local: Local<MemoryObject>,
    hold: Option<Hold<MemoryObject>>,
}

impl<'world> Held<'world> {
    pub(super) fn take(world: &'world World, local: Local<MemoryObject>) -> Option<Self> {
        world.memories.acquire(local).ok()?;
        let held = Self {
            world,
            local,
            hold: world.memories.hold(local),
        };
        held.hold.is_some().then_some(held)
    }
}

impl Deref for Held<'_> {
    type Target = MemoryObject;

    fn deref(&self) -> &MemoryObject {
        let Some(hold) = self.hold.as_ref() else {
            panic!("a held memory object lost its hold");
        };
        hold
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        drop(self.hold.take());
        ObjectRef::Memory(self.local).release(self.world);
    }
}
