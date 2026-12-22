use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use native_abi::ring::{Completion, DATA_BYTES, Opcode, Submission, flags, status};
use native_abi::{Call, PAGE_BYTES, timepage, wait, witness};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::supervisor::{CHILD_FRAMES, retire_world, usage, with_world, with_world_threads};

const PROCESSES: usize = 4;
const COPIES: usize = 16;
// Each process of a machine with paired roots needs two sets of tables.
pub(super) const FROZEN_FRAMES: u32 = 1024;
const TIMEOUT_NS: u64 = 2_000_000_000;
const ROLE_SHIFT: u32 = witness::DRAWN.trailing_zeros() - PROCESSES.ilog2();
const SAMPLE_BITS: u32 = ROLE_SHIFT - u16::BITS;
const SAMPLE_MASK: u64 = (1 << SAMPLE_BITS) - 1;
const MARKER: usize = DATA_BYTES - size_of::<u64>();
const DRAW_BYTES: usize = 32;
const STACK_BASE: u64 = 0x4010_0000;
const BOUNDARY: u64 = 1 << 30;
const ALIAS_Y: u64 = BOUNDARY + 2 * PAGE_BYTES as u64;
const ALIAS_X: u64 = BOUNDARY + 4 * PAGE_BYTES as u64;
const ALIAS_Z: u64 = BOUNDARY + 6 * PAGE_BYTES as u64;
const COW_BASE: u64 = BOUNDARY + 8 * PAGE_BYTES as u64;
const HANDLE_ALIAS: u64 = BOUNDARY + 10 * PAGE_BYTES as u64;
const FAULT_BASE: u64 = BOUNDARY + 12 * PAGE_BYTES as u64;
const FAULT_ALIAS: u64 = BOUNDARY + 14 * PAGE_BYTES as u64;
const COLD_BASE: u64 = BOUNDARY + 16 * PAGE_BYTES as u64;
const SEAL_BASE: u64 = BOUNDARY + 18 * PAGE_BYTES as u64;
const HELD_BASE: u64 = BOUNDARY + 20 * PAGE_BYTES as u64;
const WORKER: u64 = 0x434c_4f4e_4500;
static READY: AtomicUsize = AtomicUsize::new(0);
static PUBLISHED: AtomicUsize = AtomicUsize::new(0);
static DONE: AtomicUsize = AtomicUsize::new(0);
static CANCELLED: AtomicBool = AtomicBool::new(false);

fn cancel_workers() {
    CANCELLED.store(true, Ordering::Release);
    crate::event::signal();
}

pub(super) fn worker(argument: u64) -> Option<u64> {
    let index = argument.checked_sub(WORKER)?;
    if index >= COPIES as u64 {
        return None;
    }
    READY.fetch_add(1, Ordering::Release);
    crate::event::signal();
    if crate::event::until(TIMEOUT_NS, || {
        CANCELLED.load(Ordering::Acquire) || PUBLISHED.load(Ordering::Acquire) > index as usize
    })
    .is_err()
    {
        cancel_workers();
    }
    let cancelled = CANCELLED.load(Ordering::Acquire);
    if !cancelled {
        witness_rt::call(Call::RingEnter, 0);
    }
    DONE.fetch_add(1, Ordering::Release);
    crate::event::signal();
    Some(u64::from(cancelled))
}

fn start_workers(session: &mut Session) -> Result<(), Failure> {
    let pages = STACK_PAGES * COPIES as u32;
    let stack = session.memory(pages)?;
    let mapped = session.map(0, stack, STACK_BASE, pages, flags::MAP_WRITE);
    let closed = session.simple(Opcode::Close, stack);
    mapped?;
    closed?;
    for index in 0..COPIES {
        session.submit(Submission {
            offset: STACK_BASE + (index as u64 + 1) * u64::from(STACK_PAGES) * PAGE_BYTES as u64,
            second: WORKER + index as u64,
            ..Submission::simple(Opcode::ThreadCreate, 0, crate::thread_entry())
        })?;
    }
    wait_workers(&READY)
}

fn wait_workers(count: &AtomicUsize) -> Result<(), Failure> {
    crate::event::until(TIMEOUT_NS, || {
        CANCELLED.load(Ordering::Acquire) || count.load(Ordering::Acquire) == COPIES
    })?;
    if CANCELLED.load(Ordering::Acquire) {
        return Err(Failure::Child);
    }
    Ok(())
}

fn publish(
    session: &mut Session,
    request: Submission,
    published: &mut usize,
) -> Result<(), Failure> {
    let start = witness_rt::call(Call::Uptime, 0);
    loop {
        if CANCELLED.load(Ordering::Acquire) {
            return Err(Failure::Child);
        }
        while *published < COPIES && session.publish(&[request]).is_ok() {
            *published += 1;
        }
        if PUBLISHED.swap(*published, Ordering::Release) != *published {
            crate::event::signal();
        }
        if *published == COPIES {
            break;
        }
        if witness_rt::call(Call::Uptime, 0).saturating_sub(start) >= TIMEOUT_NS {
            return Err(Failure::Ring);
        }
    }
    wait_workers(&DONE)
}

fn issue(
    session: &mut Session,
    snapshot: u64,
    endpoint: u64,
    copies: &mut [Option<CopyWorld>; COPIES],
) -> Result<u64, Failure> {
    let request = Submission {
        handle: snapshot,
        ..Submission::simple(Opcode::WorldClone, 0, 0)
    };
    let first = start_workers(session)
        .and_then(|()| {
            session.publish(&[Submission {
                second: endpoint,
                ..request
            }])
        })
        .inspect_err(|_| cancel_workers())?;
    let mut published = 1;
    let issued = publish(session, request, &mut published);
    if issued.is_err() {
        cancel_workers();
        witness_rt::call(Call::RingEnter, 0);
        crate::event::until(u64::MAX, || DONE.load(Ordering::Acquire) == COPIES)?;
    }
    let mut answers = [Completion {
        token: 0,
        status: status::CANCELLED,
        value: 0,
        extra: 0,
    }; COPIES];
    let collected = session.collect(first, &mut answers[..published]);
    for (slot, done) in copies.iter_mut().zip(answers) {
        if done.status == status::OK {
            *slot = Some(CopyWorld {
                world: done.value,
                identity: done.extra,
            });
        }
    }
    issued?;
    collected?;
    for (index, done) in answers.into_iter().enumerate() {
        if done.status != status::OK {
            return Err(Failure::Refused(Opcode::WorldClone, done.status));
        }
        if done.extra == 0
            || done.extra & witness::DRAWN != 0
            || copies[..index]
                .iter()
                .flatten()
                .any(|copy| copy.identity == done.extra || copy.world == done.value)
        {
            return Err(Failure::Child);
        }
    }
    answers
        .iter()
        .find(|done| done.token == first)
        .map(|done| done.extra)
        .ok_or(Failure::Child)
}

#[derive(Clone, Copy)]
struct CopyWorld {
    world: u64,
    identity: u64,
}

struct Cohort {
    copies: [Option<CopyWorld>; COPIES],
    samples: [[u64; PROCESSES]; COPIES + 1],
}

pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    let mut cohort = Cohort {
        copies: [None; COPIES],
        samples: [[0; PROCESSES]; COPIES + 1],
    };
    let mut saved = None;
    let captured = with_world_threads(
        program,
        FROZEN_FRAMES,
        PROCESSES as u32 + 1,
        |program, world| {
            let child = Child {
                world,
                argument: witness::behaviour::CHECKPOINT,
                stack_pages: STACK_PAGES,
                grants: None,
            };
            let mut processes = [0; PROCESSES];
            for (role, process) in processes.iter_mut().enumerate() {
                let (handle, channel) = program.spawn_connected(child)?;
                *process = handle;
                handoff::send(
                    &mut program.session,
                    &mut program.data,
                    channel,
                    role as u64,
                    &[],
                )?;
                program.handle(Opcode::Close, channel)?;
            }
            freeze(program, world, PROCESSES as u64)?;
            if !matches!(
                program.spawn(child),
                Err(Failure::Refused(Opcode::ProcessSpawn, status::BUSY))
            ) {
                return Err(Failure::Child);
            }
            let snapshot = program.handle(Opcode::WorldSnapshot, world)?;
            let result = (|| {
                if snapshot.extra != PROCESSES as u64 {
                    return Err(Failure::Child);
                }
                clone_all(
                    program,
                    world,
                    processes,
                    snapshot.value,
                    &mut cohort,
                    &mut saved,
                )
            })();
            result.and(program.handle(Opcode::Close, snapshot.value).map(|_| ()))
        },
    );
    let mut result = if let Some(receipt) = saved {
        let loaded = captured.and_then(|()| {
            with_world(program, CHILD_FRAMES, |program, sibling| {
                let reserved = usage(program, sibling)?;
                reload(program, receipt, &cohort)?;
                if usage(program, sibling)? != reserved {
                    return Err(Failure::Child);
                }
                Ok(())
            })
        });
        loaded.and(program.handle(Opcode::Close, receipt).map(|_| ()))
    } else {
        captured
    };
    for copy in cohort.copies.into_iter().flatten() {
        result = result.and(program.handle(Opcode::Close, copy.world).map(|_| ()));
    }
    result
}

fn reload(program: &mut BootProgram, receipt: u64, cohort: &Cohort) -> Result<(), Failure> {
    let done = program.handle(Opcode::WorldLoad, receipt)?;
    let copy = CopyWorld {
        world: done.value,
        identity: done.extra,
    };
    let check = (|| {
        let old = cohort
            .copies
            .iter()
            .flatten()
            .find(|old| old.identity >> 32 == copy.identity >> 32)
            .ok_or(Failure::Child)?;
        if old.identity >= copy.identity
            || !matches!(
                program.handle(Opcode::WorldInspect, old.world),
                Err(Failure::Refused(Opcode::WorldInspect, status::DEAD))
            )
        {
            return Err(Failure::Child);
        }
        Ok(())
    })()
    .and_then(|_| freeze(program, copy.world, PROCESSES as u64))
    .and_then(|_| resume_copy(program, copy));
    let retired = retire_world(program, copy.world);
    let draws = check?;
    if copy.identity == 0
        || draws
            .iter()
            .any(|sample| cohort.samples.as_flattened().contains(sample))
        || draws
            .iter()
            .enumerate()
            .any(|(i, sample)| draws[..i].contains(sample))
    {
        return Err(Failure::Child);
    }
    retired
}

pub(super) fn freeze(program: &mut BootProgram, world: u64, processes: u64) -> Result<(), Failure> {
    let start = witness_rt::call(Call::Uptime, 0);
    loop {
        match program.handle(Opcode::WorldFreeze, world) {
            Err(Failure::Refused(_, status::BUSY))
                if witness_rt::call(Call::Uptime, 0).saturating_sub(start) < TIMEOUT_NS => {}
            Err(error) => return Err(error),
            Ok(done) if done.value == processes => return Ok(()),
            Ok(_) => return Err(Failure::Child),
        }
    }
}

fn clone_all(
    program: &mut BootProgram,
    source: u64,
    processes: [u64; PROCESSES],
    snapshot: u64,
    cohort: &mut Cohort,
    saved: &mut Option<u64>,
) -> Result<(), Failure> {
    let copies = &mut cohort.copies;
    let link = program.handle(Opcode::ChannelCreate, 0)?;
    let mut result = (|| {
        let connected = issue(&mut program.session, snapshot, link.extra, copies)?;
        for copy in copies.iter().flatten() {
            freeze(program, copy.world, PROCESSES as u64)?;
        }
        handoff::receive::<0>(
            &mut program.session,
            &mut program.data,
            link.value,
            connected,
        )?;
        let copy = copies[0].ok_or(Failure::Child)?;
        let changed = program.handle(Opcode::WorldSnapshot, copy.world)?.value;
        let compared = compare(&mut program.session, snapshot, changed, copy.identity)
            .and_then(|()| compare_cow(&mut program.session, snapshot, changed, copy.identity))
            .and_then(|()| match program.handle(Opcode::WorldSave, changed) {
                Err(Failure::Refused(Opcode::WorldSave, status::UNAVAILABLE)) => Ok(()),
                Err(error) => Err(error),
                Ok(done) if done.extra != 0 => {
                    *saved = Some(done.value);
                    Ok(())
                }
                Ok(_) => Err(Failure::Child),
            });
        let closed = program.handle(Opcode::Close, changed);
        compared?;
        closed?;
        for copy in copies.iter().flatten().skip(1) {
            let changed = program.handle(Opcode::WorldSnapshot, copy.world)?.value;
            let checked = compare_cow(&mut program.session, snapshot, changed, copy.identity);
            let closed = program.handle(Opcode::Close, changed);
            checked?;
            closed?;
        }
        let samples = &mut cohort.samples;
        samples[0] = resume(program, source, 0, processes)?;
        for (copy, draws) in copies.iter().flatten().zip(&mut samples[1..]) {
            *draws = resume_copy(program, *copy)?;
        }
        let draws = samples.as_flattened();
        if draws
            .iter()
            .enumerate()
            .any(|(i, sample)| draws[..i].contains(sample))
        {
            return Err(Failure::Child);
        }
        Ok(())
    })();
    result = result.and(program.handle(Opcode::Close, link.value).map(|_| ()));
    for copy in copies.iter().flatten() {
        result = result.and(program.handle(Opcode::WorldKill, copy.world).map(|_| ()));
    }
    result
}

fn compare(
    session: &mut Session,
    original: u64,
    changed: u64,
    identity: u64,
) -> Result<(), Failure> {
    let bytes = identity.to_le_bytes();
    let count = bytes.iter().filter(|&&byte| byte != 0).count();
    let first = bytes
        .iter()
        .position(|&byte| byte != 0)
        .ok_or(Failure::Child)?;
    let mut diff = |index, address| {
        session.submit(Submission {
            second: changed,
            offset: address,
            ..Submission::about(Opcode::WorldDiff, 0, original, index)
        })
    };
    for index in 0..PROCESSES as u64 {
        let equal = diff(index, BOUNDARY - PAGE_BYTES as u64)?;
        let delta = diff(index, BOUNDARY)?;
        if (equal.value, equal.extra) != (0, PAGE_BYTES as u64)
            || (delta.value, delta.extra) != (count as u64, first as u64)
        {
            return Err(Failure::Child);
        }
    }
    match diff(0, BOUNDARY + 1) {
        Err(Failure::Refused(Opcode::WorldDiff, status::BAD_BUFFER)) => Ok(()),
        _ => Err(Failure::Child),
    }
}

fn compare_cow(
    session: &mut Session,
    original: u64,
    changed: u64,
    identity: u64,
) -> Result<(), Failure> {
    let bytes = identity.to_le_bytes();
    let count = bytes.iter().filter(|&&byte| byte != 0).count();
    let first = bytes
        .iter()
        .position(|&byte| byte != 0)
        .ok_or(Failure::Child)?;
    for index in 0..PROCESSES as u64 {
        for address in [COLD_BASE, SEAL_BASE] {
            let equal = session.submit(Submission {
                second: changed,
                offset: address,
                ..Submission::about(Opcode::WorldDiff, 0, original, index)
            })?;
            if (equal.value, equal.extra) != (0, PAGE_BYTES as u64) {
                return Err(Failure::Child);
            }
        }
        for address in [COW_BASE, HANDLE_ALIAS, FAULT_BASE, FAULT_ALIAS] {
            let diff = session.submit(Submission {
                second: changed,
                offset: address,
                ..Submission::about(Opcode::WorldDiff, 0, original, index)
            })?;
            if (diff.value, diff.extra) != (count as u64, first as u64) {
                return Err(Failure::Child);
            }
        }
    }
    Ok(())
}

fn resume_copy(program: &mut BootProgram, copy: CopyWorld) -> Result<[u64; PROCESSES], Failure> {
    let mut children = [0; PROCESSES];
    for (index, handle) in children.iter_mut().enumerate() {
        *handle = program
            .session
            .submit(Submission::about(
                Opcode::WorldProcess,
                0,
                copy.world,
                index as u64,
            ))?
            .value;
    }
    resume(program, copy.world, copy.identity, children)
}

fn resume(
    program: &mut BootProgram,
    world: u64,
    identity: u64,
    processes: [u64; PROCESSES],
) -> Result<[u64; PROCESSES], Failure> {
    if program.handle(Opcode::WorldResume, world)?.value != PROCESSES as u64 {
        return Err(Failure::Child);
    }
    let mut draws = [0; PROCESSES];
    let mut seen = 0;
    let mut reported = 0;
    for process in processes {
        let (kind, value) = program.wait(process)?;
        let role = ((value & !witness::DRAWN) >> ROLE_SHIFT) as usize;
        if kind != wait::EXITED || value & witness::DRAWN == 0 || seen & (1 << role) != 0 {
            return Err(Failure::Child);
        }
        seen |= 1 << role;
        reported |= ((value >> SAMPLE_BITS) & u64::from(u16::MAX)) << (role * u16::BITS as usize);
        draws[role] = value & SAMPLE_MASK;
    }
    if reported != identity {
        return Err(Failure::Child);
    }
    Ok(draws)
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let mut marker = [0; 8];
    data.read(MARKER, &mut marker);
    if marker != [0; 8] {
        return Err(Failure::Child);
    }
    let (role, []) = handoff::read(&mut session, &mut data, entry.bootstrap_handle())?;
    if role >= PROCESSES as u64 {
        return Err(Failure::Child);
    }
    let memory = session.memory(2)?;
    let base = BOUNDARY - PAGE_BYTES as u64;
    session.map(0, memory, base, 2, flags::MAP_WRITE)?;
    session.submit(Submission {
        second: memory,
        argument: HANDLE_ALIAS,
        offset: PAGE_BYTES as u64,
        length: 1,
        flags: flags::MAP_WRITE,
        ..Submission::simple(Opcode::Map, 0, 0)
    })?;
    let fault_memory = session.memory(1)?;
    session.map(0, fault_memory, FAULT_BASE, 1, flags::MAP_WRITE)?;
    session.map(0, fault_memory, FAULT_ALIAS, 1, flags::MAP_WRITE)?;
    let cold_memory = session.memory(1)?;
    session.map(0, cold_memory, COLD_BASE, 1, flags::MAP_WRITE)?;
    let seal_memory = session.memory(1)?;
    session.map(0, seal_memory, SEAL_BASE, 1, flags::MAP_WRITE)?;
    let mapping_only = session.memory(1)?;
    session.map(0, mapping_only, COW_BASE, 1, flags::MAP_WRITE)?;
    session.simple(Opcode::Close, mapping_only)?;
    let mut page = Data::mapped(BOUNDARY);
    let stamp = (role + 1).to_le_bytes();
    let held = session.memory(1)?;
    session.map(0, held, HELD_BASE, 1, flags::MAP_WRITE)?;
    Data::mapped(HELD_BASE).write(0, &stamp);
    session.submit(Submission {
        argument: HELD_BASE,
        length: 1,
        ..Submission::simple(Opcode::Unmap, 0, 0)
    })?;
    let held = session
        .submit(Submission {
            handle: held,
            flags: flags::SEAL_READ,
            ..Submission::simple(Opcode::MemorySeal, 0, 0)
        })?
        .value;
    let mut alias = Data::mapped(HANDLE_ALIAS);
    alias.read(0, &mut marker);
    if marker != [0; 8] {
        return Err(Failure::Child);
    }
    alias.write(size_of::<u64>(), &stamp);
    if role == 0 {
        let sealed = blank_read(&mut session)?;
        session.map(0, sealed, ALIAS_Y, 1, 0)?;
        session.map(0, sealed, ALIAS_X, 1, 0)?;
        session.simple(Opcode::Close, sealed)?;
    }
    Data::mapped(base).write(0, &(!role).to_le_bytes());
    let before = draw(&mut session, &data)?;
    let generation = witness_rt::time_word(entry, timepage::constants::GENERATION);
    let mut identity = witness_rt::checkpoint();
    data.read(MARKER, &mut marker);
    let current = witness_rt::time_word(entry, timepage::constants::GENERATION);
    if identity & witness::DRAWN != 0
        || read(&data) != before
        || marker != [0; 8]
        || current != if identity == 0 { generation } else { identity }
    {
        return Err(Failure::Child);
    }
    if role == 0 {
        Data::mapped(ALIAS_X).read(0, &mut marker);
        if marker != [0; 8] {
            return Err(Failure::Child);
        }
        Data::mapped(ALIAS_Y).read(0, &mut marker);
        if marker != [0; 8] {
            return Err(Failure::Child);
        }
    }
    Data::mapped(COW_BASE).read(0, &mut marker);
    if marker != [0; 8] {
        return Err(Failure::Child);
    }
    for address in [HANDLE_ALIAS, FAULT_BASE, FAULT_ALIAS, COLD_BASE, SEAL_BASE] {
        Data::mapped(address).read(0, &mut marker);
        if marker != [0; 8] {
            return Err(Failure::Child);
        }
    }
    let delta = session.rekey_delta();
    let mut memory = memory ^ delta;
    let mut fault_memory = fault_memory ^ delta;
    let mut cold_memory = cold_memory ^ delta;
    let seal_memory = seal_memory ^ delta;
    let mut held = held ^ delta;
    let mut endpoint = entry.bootstrap_handle() ^ delta;
    if (identity == 0) != (delta == 0)
        || !matches!(
            session.simple(Opcode::Close, mapping_only ^ delta),
            Err(Failure::Refused(Opcode::Close, status::BAD_HANDLE))
        )
    {
        return Err(Failure::Child);
    }
    session.submit(Submission {
        handle: memory,
        second: memory,
        offset: PAGE_BYTES as u64,
        length: 8,
        ..Submission::simple(Opcode::MemoryCopy, 0, 0)
    })?;
    Data::mapped(HANDLE_ALIAS).read(0, &mut marker);
    if u64::from_le_bytes(marker) != !role {
        return Err(Failure::Child);
    }
    page.read(0, &mut marker);
    if u64::from_le_bytes(marker) != !role {
        return Err(Failure::Child);
    }
    session.submit(Submission {
        handle: memory,
        second: fault_memory,
        offset: PAGE_BYTES as u64,
        length: 8,
        ..Submission::simple(Opcode::MemoryCopy, 0, 0)
    })?;
    Data::mapped(HANDLE_ALIAS).read(0, &mut marker);
    if marker != [0; 8] {
        return Err(Failure::Child);
    }
    page.write(0, &identity.to_le_bytes());
    Data::mapped(COW_BASE).write(0, &identity.to_le_bytes());
    Data::mapped(FAULT_BASE).write(0, &identity.to_le_bytes());
    Data::mapped(FAULT_ALIAS).read(0, &mut marker);
    if u64::from_le_bytes(marker) != identity {
        return Err(Failure::Child);
    }
    session.submit(Submission {
        handle: memory,
        second: fault_memory,
        offset: PAGE_BYTES as u64,
        length: 8,
        ..Submission::simple(Opcode::MemoryCopy, 0, 0)
    })?;
    Data::mapped(HANDLE_ALIAS).read(0, &mut marker);
    if u64::from_le_bytes(marker) != identity {
        return Err(Failure::Child);
    }
    if !matches!(
        session.map(0, held, HELD_BASE, 1, flags::MAP_WRITE),
        Err(Failure::Refused(Opcode::Map, status::DENIED))
    ) {
        return Err(Failure::Child);
    }
    session.map(0, held, HELD_BASE, 1, 0)?;
    // Only one process of one copy was given a peer.
    if identity != 0 {
        match handoff::send(&mut session, &mut data, endpoint, identity, &[]) {
            Ok(()) | Err(Failure::Refused(Opcode::ChannelWrite, status::DEAD)) => {}
            Err(failure) => return Err(failure),
        }
    }
    let mut fresh = draw(&mut session, &data)?;
    if fresh == before {
        return Err(Failure::Child);
    }
    data.write(MARKER, &(!identity).to_le_bytes());
    if identity != 0 {
        session.submit(Submission {
            argument: SEAL_BASE,
            length: 1,
            ..Submission::simple(Opcode::Unmap, 0, 0)
        })?;
        let sealed = session
            .submit(Submission {
                handle: seal_memory,
                flags: flags::SEAL_READ,
                ..Submission::simple(Opcode::MemorySeal, 0, 0)
            })?
            .value;
        if !matches!(
            session.map(0, sealed, SEAL_BASE, 1, flags::MAP_WRITE),
            Err(Failure::Refused(Opcode::Map, status::DENIED))
        ) {
            return Err(Failure::Child);
        }
        session.map(0, sealed, SEAL_BASE, 1, 0)?;
        Data::mapped(SEAL_BASE).read(0, &mut marker);
        if marker != [0; 8] {
            return Err(Failure::Child);
        }
        session.simple(Opcode::Close, sealed)?;
        if role == 1 {
            let first = blank_read(&mut session)?;
            session.map(0, first, ALIAS_Y, 1, 0)?;
            session.simple(Opcode::Close, first)?;
            let second = blank_read(&mut session)?;
            session.map(0, second, ALIAS_X, 1, 0)?;
            session.map(0, second, ALIAS_Z, 1, 0)?;
            session.simple(Opcode::Close, second)?;
            for address in [ALIAS_Y, ALIAS_X, ALIAS_Z] {
                Data::mapped(address).read(0, &mut marker);
                if marker != [0; 8] {
                    return Err(Failure::Child);
                }
            }
        }
        let next = witness_rt::checkpoint();
        Data::mapped(COW_BASE).read(0, &mut marker);
        if u64::from_le_bytes(marker) != identity {
            return Err(Failure::Child);
        }
        if next != 0 {
            let second_delta = session.rekey_delta();
            if next == identity
                || next & witness::DRAWN != 0
                || second_delta == 0
                || witness_rt::time_word(entry, timepage::constants::GENERATION) != next
            {
                return Err(Failure::Child);
            }
            memory ^= second_delta;
            fault_memory ^= second_delta;
            cold_memory ^= second_delta;
            held ^= second_delta;
            endpoint ^= second_delta;
            identity = next;
            if !matches!(
                handoff::send(&mut session, &mut data, endpoint, identity, &[]),
                Err(Failure::Refused(Opcode::ChannelWrite, status::DEAD))
            ) {
                return Err(Failure::Child);
            }
            let previous = fresh;
            fresh = draw(&mut session, &data)?;
            if fresh == previous {
                return Err(Failure::Child);
            }
            data.write(MARKER, &(!identity).to_le_bytes());
            page.write(0, &identity.to_le_bytes());
            Data::mapped(COW_BASE).write(0, &identity.to_le_bytes());
            Data::mapped(FAULT_BASE).write(0, &identity.to_le_bytes());
            Data::mapped(FAULT_ALIAS).read(0, &mut marker);
            if u64::from_le_bytes(marker) != identity {
                return Err(Failure::Child);
            }
            if witness_rt::checkpoint() != 0 {
                return Err(Failure::Child);
            }
        }
    }
    page.read(0, &mut marker);
    if u64::from_le_bytes(marker) != identity {
        return Err(Failure::Child);
    }
    Data::mapped(COW_BASE).read(0, &mut marker);
    if u64::from_le_bytes(marker) != identity {
        return Err(Failure::Child);
    }
    for address in [HANDLE_ALIAS, FAULT_BASE, FAULT_ALIAS] {
        Data::mapped(address).read(0, &mut marker);
        if u64::from_le_bytes(marker) != identity {
            return Err(Failure::Child);
        }
    }
    for address in [BOUNDARY, HANDLE_ALIAS] {
        Data::mapped(address).read(size_of::<u64>(), &mut marker);
        if marker != stamp {
            return Err(Failure::Child);
        }
    }
    Data::mapped(COLD_BASE).read(0, &mut marker);
    if marker != [0; 8] {
        return Err(Failure::Child);
    }
    Data::mapped(SEAL_BASE).read(0, &mut marker);
    if marker != [0; 8] {
        return Err(Failure::Child);
    }
    Data::mapped(HELD_BASE).read(0, &mut marker);
    if marker != stamp {
        return Err(Failure::Child);
    }
    session.simple(Opcode::Close, held)?;
    session.simple(Opcode::Close, endpoint)?;
    session.simple(Opcode::Close, memory)?;
    session.simple(Opcode::Close, fault_memory)?;
    session.simple(Opcode::Close, cold_memory)?;
    if identity == 0 {
        session.simple(Opcode::Close, seal_memory)?;
    }
    data.read(MARKER, &mut marker);
    let echo = session.submit(Submission::simple(
        Opcode::Echo,
        0,
        u64::from_le_bytes(marker),
    ))?;
    if echo.value != !identity || read(&data) != fresh {
        return Err(Failure::Child);
    }
    let limb = (identity >> (role * u64::from(u16::BITS))) & u64::from(u16::MAX);
    let sample = u64::from_le_bytes(fresh.first_chunk().copied().ok_or(Failure::Child)?);
    Ok(witness::DRAWN | (role << ROLE_SHIFT) | (limb << SAMPLE_BITS) | (sample & SAMPLE_MASK))
}

fn blank_read(session: &mut Session) -> Result<u64, Failure> {
    let object = session.memory(1)?;
    Ok(session
        .submit(Submission {
            handle: object,
            flags: flags::SEAL_READ,
            ..Submission::simple(Opcode::MemorySeal, 0, 0)
        })?
        .value)
}

fn draw(session: &mut Session, data: &Data) -> Result<[u8; DRAW_BYTES], Failure> {
    let request = Submission::simple(Opcode::Random, 0, 0).bytes(0, 0, DRAW_BYTES as u32);
    if session.submit(request)?.value != DRAW_BYTES as u64 {
        return Err(Failure::Child);
    }
    Ok(read(data))
}

fn read(data: &Data) -> [u8; DRAW_BYTES] {
    let mut bytes = [0; DRAW_BYTES];
    data.read(0, &mut bytes);
    bytes
}
