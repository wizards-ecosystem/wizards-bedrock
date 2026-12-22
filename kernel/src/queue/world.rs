use boot_record::{Fact, Record, WorldClone};
use native_abi::Rights;
use native_abi::metrics::BYTES as METRICS_BYTES;
use native_abi::ring::flags::REPLAY;
use native_abi::ring::{Completion, Opcode, Submission, status};
use native_abi::world::{BYTES, VERSION, flags, offset};
use world_tree::{Limits, NodeRef};
use wost::arch::current::cpu::CounterAccess;

use super::memory::Held;
use super::{PendingKind, Process, Queue, answer, memory, refuse, unresolved};
use crate::arena::Local;
use crate::channel::Endpoint;
use crate::handle::HandleError;
use crate::memory::Kind;
use crate::object::ObjectRef;
use crate::policy::{Allowed, Site};
use crate::thread::ThreadContext;
use crate::world::recording::{self, Direction, Log};
use crate::world::snapshot::{self, DIGEST_BYTES, Snapshot};
use crate::world::{KillRefusal, Killer, Recording, Refusal, Request, Time, World};

const RIGHTS: Rights = Rights::DUPLICATE
    .union(Rights::TRANSFER)
    .union(Rights::INSPECT)
    .union(Rights::SPAWN)
    .union(Rights::FREEZE)
    .union(Rights::KILL);

const QUOTA_RIGHTS: Rights = Rights::TRANSFER.union(Rights::MODIFY);

pub(super) fn snapshot(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    if crate::world::root() != Some(process.here.world) {
        return refuse(token, status::DENIED);
    }
    let start = (crate::time::now_ns(), crate::thread::processor_ns());
    let Ok(slot) = process.table_ref.reserve_slot() else {
        return refuse(token, status::NO_HANDLE_SLOT);
    };
    let result = match submission.opcode {
        Opcode::WorldSnapshot => {
            let wanted = Rights::FREEZE.union(Rights::SPAWN).union(Rights::INSPECT);
            resolve(&mut process, submission.handle, wanted)
                .and_then(|node| snapshot::capture(process.context, process.world, node))
                .map(|(local, count)| {
                    (
                        ObjectRef::Snapshot(local),
                        Rights::SPAWN.union(Rights::INSPECT),
                        u64::from(count),
                    )
                })
        }
        Opcode::WorldClone | Opcode::WorldSave | Opcode::WorldLoad => {
            let local = match named(&mut process, submission.handle, Rights::SPAWN) {
                Ok(local) => local,
                Err(code) => return refuse(token, code),
            };
            if submission.opcode == Opcode::WorldSave {
                snapshot::save(process.context, process.world, local)
                    .map(|(saved, bytes)| (ObjectRef::Snapshot(saved), Rights::SPAWN, bytes))
            } else {
                let restored = if submission.opcode == Opcode::WorldClone {
                    clone(&mut process, local, submission.second, None)
                } else {
                    snapshot::load(process.context, process.world, local)
                };
                restored.map(|(node, identity)| (ObjectRef::World(node), RIGHTS, identity))
            }
        }
        Opcode::WorldImport => import(&mut process, submission).map(|(local, count)| {
            (
                ObjectRef::Snapshot(local),
                Rights::SPAWN.union(Rights::INSPECT),
                u64::from(count),
            )
        }),
        Opcode::WorldProcess => {
            let Ok(index) = u32::try_from(submission.argument) else {
                return refuse(token, status::NOT_FOUND);
            };
            resolve(&mut process, submission.handle, Rights::INSPECT)
                .and_then(|node| snapshot::observation(process.world, node, index))
                .map(|local| (ObjectRef::Process(local), super::process::PROCESS_RIGHTS, 0))
        }
        _ => Err(status::UNKNOWN_OPCODE),
    };
    let (object, rights, extra) = match result {
        Ok(result) => result,
        Err(reason) => return refuse(token, reason),
    };
    match slot.install(process.context, object, Allowed::minted(rights)) {
        Ok(handle) => {
            let elapsed = crate::time::now_ns().saturating_sub(start.0);
            let ran = crate::thread::processor_ns().saturating_sub(start.1);
            match submission.opcode {
                Opcode::WorldClone => {
                    crate::info!("{}", Record::WorldClone(WorldClone { elapsed, ran }));
                }
                Opcode::WorldLoad => {
                    crate::info!("{}", Record::WorldResume(elapsed));
                    crate::info!("{}", Record::Fact(Fact::WorldRestored));
                }
                _ => {}
            }
            Completion {
                extra,
                ..answer(token, handle)
            }
        }
        Err(_) => {
            if let ObjectRef::World(node) = object {
                crate::world::kill(node);
            } else {
                object.release(process.world);
            }
            refuse(token, status::BAD_HANDLE)
        }
    }
}

fn named(
    process: &mut Process<'_, '_>,
    handle: u64,
    wanted: Rights,
) -> Result<Local<Snapshot>, u32> {
    match process.table.resolve(process.context, handle) {
        Ok((ObjectRef::Snapshot(local), rights)) if rights.contains(wanted) => Ok(local),
        Ok(_) => Err(status::DENIED),
        Err(error) => Err(unresolved(error)),
    }
}

// The stream can hold code, so its executable pages need a handle of the quota they are charged to,
// as sealing them would.
fn import(
    process: &mut Process<'_, '_>,
    submission: Submission,
) -> Result<(Local<Snapshot>, u32), u32> {
    memory::code_quota(process, submission.handle, Rights::MODIFY)?;
    let from = memory::resolve(process, submission.argument, Rights::READ)?;
    let base = base(
        process,
        submission.second,
        Rights::SPAWN.union(Rights::INSPECT),
    )?;
    let from = Held::take(process.world, from).ok_or(status::BAD_HANDLE)?;
    snapshot::import(
        process.context,
        process.world,
        base,
        &from,
        submission.offset,
    )
}

fn base(
    process: &mut Process<'_, '_>,
    handle: u64,
    wanted: Rights,
) -> Result<Option<Local<Snapshot>>, u32> {
    (handle != 0)
        .then(|| named(process, handle, wanted))
        .transpose()
}

pub(super) fn export(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    if crate::world::root() != Some(process.here.world) {
        return refuse(token, status::DENIED);
    }
    let resolved = (|| {
        let wanted = Rights::SPAWN.union(Rights::INSPECT);
        let snapshot = named(&mut process, submission.handle, wanted)?;
        let base = base(&mut process, submission.second, Rights::INSPECT)?;
        let into = memory::resolve(&mut process, submission.argument, Rights::WRITE)?;
        memory::pin(process.world, into, Kind::Sealable)?;
        Ok((snapshot, base, into))
    })();
    let (snapshot, base, into) = match resolved {
        Ok(resolved) => resolved,
        Err(code) => return refuse(token, code),
    };
    let written = match process.world.memories.hold(into) {
        Some(into) => snapshot::export(process.world, snapshot, base, &into),
        None => Err((status::DEAD, 0)),
    };
    crate::memory::unpin(process.world, into);
    match written {
        Ok(length) => answer(token, length),
        Err((code, extra)) => Completion {
            extra,
            ..refuse(token, code)
        },
    }
}

// A clone recorded from its first instruction into the memory object `argument` names, or replayed
// from the log that object starts with. Completes with the world's handle and the log's, whose close
// ends the world.
pub(super) fn record(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    if crate::world::root() != Some(process.here.world) {
        return refuse(token, status::DENIED);
    }
    if !crate::time::is_calibrated() {
        return refuse(token, status::UNAVAILABLE);
    }
    let (Ok(world_slot), Ok(log_slot)) = (
        process.table_ref.reserve_slot(),
        process.table_ref.reserve_slot(),
    ) else {
        return refuse(token, status::NO_HANDLE_SLOT);
    };
    let direction = if submission.flags & REPLAY == 0 {
        Direction::Record
    } else {
        Direction::Replay
    };
    let log = match open_log(&mut process, submission.argument, direction) {
        Ok(log) => log,
        Err(code) => return refuse(token, code),
    };
    let recording = Some(Recording::new(process.here.world, log, direction));
    let cloned = named(&mut process, submission.handle, Rights::SPAWN)
        .and_then(|snapshot| clone(&mut process, snapshot, submission.second, recording));
    let node = match cloned {
        Ok((node, _)) => node,
        Err(code) => {
            recording::release(process.world, log);
            return refuse(token, code);
        }
    };
    // One handle and no right to move or copy it, so the log's memory has one reader.
    let logged = log_slot.install(
        process.context,
        ObjectRef::Log(log),
        Allowed::minted(Rights::WRITE),
    );
    let Ok(logged) = logged else {
        recording::release(process.world, log);
        return refuse(token, status::BAD_HANDLE);
    };
    match world_slot.install(
        process.context,
        ObjectRef::World(node),
        Allowed::minted(RIGHTS),
    ) {
        Ok(handle) => Completion {
            extra: logged,
            ..answer(token, handle)
        },
        Err(_) => {
            let _ = process.table.close(process.context, process.world, logged);
            refuse(token, status::BAD_HANDLE)
        }
    }
}

fn open_log(
    process: &mut Process<'_, '_>,
    handle: u64,
    direction: Direction,
) -> Result<Local<Log>, u32> {
    let memory = memory::resolve(process, handle, Rights::READ.union(Rights::WRITE))?;
    memory::pin(process.world, memory, Kind::Sealable)?;
    recording::create(
        process.context,
        process.world,
        memory,
        process.here,
        direction,
    )
}

// `second` is 0 or an endpoint handle that leaves the caller's table only with the new world.
fn clone(
    process: &mut Process<'_, '_>,
    snapshot: Local<Snapshot>,
    second: u64,
    recording: Option<Recording>,
) -> Result<(NodeRef, u64), u32> {
    if second == 0 {
        return snapshot::instantiate(process.context, process.world, snapshot, None, recording);
    }
    let rights = snapshot::reconnect_rights(process.world, snapshot)?;
    give(process, (second, rights), |context, world, endpoint| {
        snapshot::instantiate(context, world, snapshot, Some(endpoint), recording)
    })
}

// The endpoint `named` leaves the caller's table only if `place` takes it.
pub(super) fn give<R>(
    process: &mut Process<'_, '_>,
    named: (u64, Rights),
    place: impl FnOnce(&mut ThreadContext, &World, Local<Endpoint>) -> Result<R, u32>,
) -> Result<R, u32> {
    let named = [named];
    let mut moved = [None];
    process
        .table
        .take(
            process.context,
            (process.world, Site::Spawn),
            &named,
            &mut moved,
        )
        .map_err(|error| match error {
            HandleError::Denied => status::DENIED,
            error => unresolved(error),
        })?;
    let placed = match moved {
        [Some((ObjectRef::Endpoint(endpoint), _))] => {
            place(process.context, process.world, endpoint)
        }
        _ => Err(status::DENIED),
    };
    if placed.is_ok() {
        process.table.erase(process.context, &named);
    } else {
        process.table.restore(process.context, &named);
    }
    placed
}

pub(super) fn digest(
    queue: &Queue,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Completion {
    let token = submission.token;
    if crate::world::root() != Some(process.here.world) {
        return refuse(token, status::DENIED);
    }
    let (Some(buffer), Ok(at)) = (
        queue.buffer(submission.buffer),
        usize::try_from(submission.at),
    ) else {
        return refuse(token, status::BAD_BUFFER);
    };
    if (submission.length as usize) < DIGEST_BYTES {
        return refuse(token, status::BAD_BUFFER);
    }
    let digest = named(&mut process, submission.handle, Rights::INSPECT)
        .and_then(|local| snapshot::digest(process.world, local));
    match digest {
        Ok(digest) if buffer.write(at, &digest) => answer(token, DIGEST_BYTES as u64),
        Ok(_) => refuse(token, status::BAD_BUFFER),
        Err(reason) => refuse(token, reason),
    }
}

pub(super) fn diff(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    if crate::world::root() != Some(process.here.world) {
        return refuse(token, status::DENIED);
    }
    let result = (|| {
        let left = named(&mut process, submission.handle, Rights::INSPECT)?;
        let right = named(&mut process, submission.second, Rights::INSPECT)?;
        let index = u32::try_from(submission.argument).map_err(|_| status::NOT_FOUND)?;
        snapshot::diff(process.world, left, right, index, submission.offset)
    })();
    match result {
        Ok((count, first)) => Completion {
            extra: first as u64,
            ..answer(token, count as u64)
        },
        Err(reason) => refuse(token, reason),
    }
}

pub(super) fn control(
    mut process: Process<'_, '_>,
    submission: Submission,
    operation: fn(NodeRef) -> Result<u32, u32>,
) -> Completion {
    let token = submission.token;
    if Some(process.here.world) != crate::world::root() {
        return refuse(token, status::DENIED);
    }
    match resolve(&mut process, submission.handle, Rights::FREEZE).and_then(operation) {
        Ok(count) => answer(token, u64::from(count)),
        Err(status) => refuse(token, status),
    }
}

// The new world is a child of the caller's, and the handle is the only way back to it.
pub(super) fn create(
    queue: &Queue,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Completion {
    let token = submission.token;
    let mut bytes = [0; BYTES];
    let bounds = Submission {
        length: BYTES as u32,
        ..submission
    };
    if !submission.at.is_multiple_of(8) || queue.read_data(&bounds, &mut bytes) != Some(BYTES) {
        return refuse(token, status::BAD_BUFFER);
    }
    let word =
        |at: usize| u32::from_le_bytes([bytes[at], bytes[at + 1], bytes[at + 2], bytes[at + 3]]);
    let double = |at: usize| u64::from(word(at)) | u64::from(word(at + 4)) << 32;
    let code_pages = word(offset::CODE_PAGES);
    if word(offset::VERSION) != VERSION
        || word(offset::FLAGS) & !flags::RAW_TIME != 0
        || word(offset::RESERVED) != 0
        || (code_pages == 0) != (submission.second == 0)
    {
        return refuse(token, status::DENIED);
    }
    if code_pages != 0
        && let Err(code) = memory::code_quota(&mut process, submission.second, Rights::MODIFY)
    {
        return refuse(token, code);
    }
    let request = Request {
        per_colour: word(offset::FRAMES_PER_COLOUR),
        mask: double(offset::COLOUR_MASK),
        limits: Limits {
            descendants: word(offset::DESCENDANTS),
            threads: word(offset::THREADS),
            handles: word(offset::HANDLES),
        },
        time: Time {
            precision_ns: double(offset::PRECISION_NS),
            counter: if word(offset::FLAGS) & flags::RAW_TIME == 0 {
                CounterAccess::Trapped
            } else {
                CounterAccess::Raw
            },
            recording: None,
        },
        code_pages,
    };
    let reserve = || process.table_ref.reserve_slot();
    let (Ok(reservation), Ok(quota_slot)) =
        (reserve(), (code_pages != 0).then(reserve).transpose())
    else {
        return refuse(token, status::NO_HANDLE_SLOT);
    };
    let node = match crate::world::create(process.context, process.here.world, request) {
        Ok(node) => node,
        Err(Refusal::NoMemory) => return refuse(token, status::NO_MEMORY),
        Err(Refusal::Limit) => return refuse(token, status::LIMIT),
        Err(Refusal::Denied) => return refuse(token, status::DENIED),
        Err(Refusal::Dead) => return refuse(token, status::DEAD),
        Err(Refusal::NoQuota) => return refuse(token, status::NO_QUOTA),
    };
    let quota = ObjectRef::CodeQuota(node);
    let granted = quota_slot
        .map(|slot| slot.install(process.context, quota, Allowed::minted(QUOTA_RIGHTS)))
        .transpose();
    let Ok(granted) = granted else {
        crate::world::kill(node);
        return refuse(token, status::BAD_HANDLE);
    };
    match reservation.install(
        process.context,
        ObjectRef::World(node),
        Allowed::minted(RIGHTS),
    ) {
        Ok(handle) => Completion {
            extra: granted.unwrap_or(0),
            ..answer(token, handle)
        },
        Err(_) => {
            if let Some(handle) = granted {
                let _ = process.table.close(process.context, process.world, handle);
            }
            crate::world::kill(node);
            refuse(token, status::BAD_HANDLE)
        }
    }
}

// Descendants detach before the parent can surrender its scheduling index.
pub(super) fn kill(
    queue: &Queue,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Option<Completion> {
    let token = submission.token;
    let node = match resolve(&mut process, submission.handle, Rights::KILL) {
        Ok(node) => node,
        Err(status) => return Some(refuse(token, status)),
    };
    let Some((pending, entry)) = queue.pending.lock_leaf().insert(token, PendingKind::Kill) else {
        return Some(refuse(token, status::NO_ROOM));
    };
    let killer = Killer {
        queue: process.here,
        pending,
        id: entry.id,
    };
    let refused = match crate::world::kill_for(node, killer) {
        Ok(()) => return None,
        Err(KillRefusal::Dead) => status::DEAD,
        Err(KillRefusal::Root) => status::DENIED,
        Err(KillRefusal::Full) => status::NO_ROOM,
    };
    queue.pending.lock_leaf().slots[pending] = None;
    Some(refuse(token, refused))
}

// Handle 0 names the caller's own world.
fn inspected(process: &mut Process<'_, '_>, handle: u64) -> Result<NodeRef, u32> {
    match handle {
        0 => Ok(process.here.world),
        handle => resolve(process, handle, Rights::INSPECT),
    }
}

pub(super) fn inspect(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let node = match inspected(&mut process, submission.handle) {
        Ok(node) => node,
        Err(status) => return refuse(token, status),
    };
    if submission.flags == native_abi::ring::flags::WORLD_SERVICE {
        use crate::world::registry;
        // Exact physical reads distinguish hits in the shared controller cache.
        if Some(process.here.world) != crate::world::root() {
            return refuse(token, status::DENIED);
        }
        let Some(world) = registry::hold(node) else {
            return refuse(token, status::DEAD);
        };
        if registry::state(node) != Some(world_tree::WorldState::Live) {
            return refuse(token, status::DEAD);
        }
        let Some(clock) = registry::clock(process.here.world) else {
            return refuse(token, status::DEAD);
        };
        let quantum = clock.precision_ns().max(1);
        let ns = crate::thread::service_ns(world.node());
        return Completion {
            extra: super::work::consumed(world.node()),
            ..answer(token, ns - ns % quantum)
        };
    }
    match crate::world::inspect(node) {
        Some((reserved, used)) => Completion {
            extra: used as u64,
            ..answer(token, reserved as u64)
        },
        None => refuse(token, status::DEAD),
    }
}

pub(super) fn metrics(
    queue: &Queue,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Completion {
    let token = submission.token;
    let node = match inspected(&mut process, submission.handle) {
        Ok(node) => node,
        Err(status) => return refuse(token, status),
    };
    let (Some(buffer), Ok(at)) = (
        queue.buffer(submission.buffer),
        usize::try_from(submission.at),
    ) else {
        return refuse(token, status::BAD_BUFFER);
    };
    if (submission.length as usize) < METRICS_BYTES {
        return refuse(token, status::BAD_BUFFER);
    }
    let Some(record) = crate::world::metrics(node, process.here.world) else {
        return refuse(token, status::DEAD);
    };
    if buffer.write(at, &record.encode()) {
        answer(token, METRICS_BYTES as u64)
    } else {
        refuse(token, status::BAD_BUFFER)
    }
}

pub(super) fn resolve(
    process: &mut Process<'_, '_>,
    handle: u64,
    wanted: Rights,
) -> Result<NodeRef, u32> {
    let (object, rights) = process
        .table
        .resolve(process.context, handle)
        .map_err(unresolved)?;
    let ObjectRef::World(node) = object else {
        return Err(status::DENIED);
    };
    if !rights.contains(wanted) {
        return Err(status::DENIED);
    }
    Ok(node)
}
