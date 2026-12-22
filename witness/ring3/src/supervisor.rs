use core::num::NonZeroU32;
use core::sync::atomic::{AtomicU32, Ordering};

use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::{ECHO, FAULT};
use native_abi::{wait, witness, world};
use witness_rt::Entry;

use crate::boot_program::{BootGrants, BootProgram, Child, Failure, STACK_PAGES};
use crate::handoff;
use crate::{block_driver, boot_directory};

pub(super) const CHILD_FRAMES: u32 = 8192;
const SMALL_FRAMES: u32 = 512;
const PROBE_FRAMES_PER_COLOUR: u32 = 8;
const INVALID_OPCODE_VECTOR: u64 = 6;
static COLOURS: AtomicU32 = AtomicU32::new(0);

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut program = BootProgram::open(entry)?;
    if let Some(store) = program.grants.image_store {
        return crate::stored_image::exercise(&mut program, store);
    }
    if entry.argument() == witness::behaviour::SUPERVISOR_BLOCK_BENCH {
        return block_driver::exercise_bench(&mut program);
    }
    if entry.argument() == witness::behaviour::SUPERVISOR_E1000E {
        return crate::e1000e::exercise(&mut program);
    }
    if entry.argument() == witness::behaviour::SUPERVISOR_NVME {
        return crate::nvme_driver::exercise(&mut program);
    }
    if entry.argument() == witness::behaviour::SUPERVISOR_NETWORK {
        return crate::network::exercise(&mut program, false);
    }
    if entry.argument() == witness::behaviour::SUPERVISOR_NET_BENCH {
        return crate::network::exercise(&mut program, true);
    }
    with_world(&mut program, CHILD_FRAMES, |program, sibling| {
        with_world(program, SMALL_FRAMES, |program, constrained| {
            refuse_overfill(program, constrained, sibling)
        })?;
        observe(program, sibling, ECHO, (wait::EXITED, witness::AGREED))
    })?;
    with_world(&mut program, CHILD_FRAMES, |program, child| {
        observe(
            program,
            child,
            FAULT,
            (wait::FAULTED, INVALID_OPCODE_VECTOR),
        )
    })?;
    crate::private_page::exercise(&mut program)?;
    crate::checkpoint::exercise(&mut program)?;
    let endpoints = with_world(&mut program, CHILD_FRAMES, handoff::take)?;
    with_world(&mut program, CHILD_FRAMES, |program, successor| {
        handoff::give(program, successor, endpoints)
    })?;
    crate::tmpfs::exercise(&mut program)?;
    let block = block_driver::exercise(&mut program)?;
    let verdict = if let Some(handle) = program.grants.directory {
        let before = service(&mut program, 0)?;
        boot_directory::list(
            &mut program.session,
            &mut program.data,
            handle,
            |_, _, _, _| Ok(()),
        )?;
        let after = service(&mut program, 0)?;
        if after.0 < before.0 || after.1 <= before.1 {
            return Err(Failure::Child);
        }
        match block {
            block_driver::Outcome::Unavailable => witness::SUPERVISOR_AGREED,
            block_driver::Outcome::ReadRestart => witness::SUPERVISOR_BLOCK_RESTART_AGREED,
            block_driver::Outcome::WriteRecovery(report) => report.encode(),
        }
    } else {
        witness::SUPERVISOR_NO_DIRECTORY
    };
    if let (Some(console), Some(input)) = (program.grants.console, program.grants.input) {
        let child = program.spawn(Child {
            world: 0,
            argument: witness::behaviour::TERMINAL,
            stack_pages: STACK_PAGES,
            grants: Some(BootGrants {
                directory: program.grants.directory,
                console: Some(console),
                input: Some(input),
                ..BootGrants::default()
            }),
        })?;
        program.handle(Opcode::Close, child)?;
    }
    Ok(verdict)
}

pub(super) fn with_world<T>(
    program: &mut BootProgram,
    frames: u32,
    run: impl FnOnce(&mut BootProgram, u64) -> Result<T, Failure>,
) -> Result<T, Failure> {
    with_world_threads(program, frames, 1, run)
}

pub(super) fn with_world_threads<T>(
    program: &mut BootProgram,
    frames: u32,
    threads: u32,
    run: impl FnOnce(&mut BootProgram, u64) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let child = create_world(program, frames, threads)?;
    let result = run(program, child);
    let retired = retire_world(program, child);
    let value = result?;
    retired?;
    Ok(value)
}

pub(super) fn create_world(
    program: &mut BootProgram,
    frames: u32,
    threads: u32,
) -> Result<u64, Failure> {
    if COLOURS.load(Ordering::Relaxed) == 0 {
        let probe = request_world(program, PROBE_FRAMES_PER_COLOUR, 1)?;
        let reserved = usage(program, probe).map(|(reserved, _)| reserved);
        retire_world(program, probe)?;
        let colours = u32::try_from(reserved? / u64::from(PROBE_FRAMES_PER_COLOUR))
            .map_err(|_| Failure::Child)?;
        COLOURS.store(colours, Ordering::Relaxed);
    }
    let colours = NonZeroU32::new(COLOURS.load(Ordering::Relaxed)).ok_or(Failure::Child)?;
    request_world(program, frames.div_ceil(colours.get()), threads)
}

fn request_world(
    program: &mut BootProgram,
    frames_per_colour: u32,
    threads: u32,
) -> Result<u64, Failure> {
    let mut request = [0; world::BYTES];
    for (at, value) in [
        (world::offset::VERSION, world::VERSION),
        (world::offset::FRAMES_PER_COLOUR, frames_per_colour),
        (world::offset::THREADS, threads),
        (world::offset::HANDLES, 8),
    ] {
        request[at..][..4].copy_from_slice(&value.to_le_bytes());
    }
    Ok(program.request(Opcode::WorldCreate, &request)?.value)
}

pub(super) fn retire_world(program: &mut BootProgram, child: u64) -> Result<(), Failure> {
    let killed = program.handle(Opcode::WorldKill, child);
    let closed = program.handle(Opcode::Close, child);
    killed?;
    closed?;
    Ok(())
}

fn refuse_overfill(
    program: &mut BootProgram,
    constrained: u64,
    sibling: u64,
) -> Result<(), Failure> {
    let budget = usage(program, constrained)?;
    let untouched = usage(program, sibling)?;
    let stack_pages = u32::try_from(budget.0)
        .ok()
        .and_then(|pages| pages.checked_add(1))
        .ok_or(Failure::Child)?;
    match program.spawn(Child {
        world: constrained,
        argument: ECHO,
        stack_pages,
        grants: None,
    }) {
        Err(Failure::Refused(Opcode::ProcessSpawn, status::NO_MEMORY)) => {}
        Err(failure) => return Err(failure),
        Ok(_) => return Err(Failure::Child),
    }
    if usage(program, constrained)? != budget || usage(program, sibling)? != untouched {
        return Err(Failure::Child);
    }
    Ok(())
}

pub(super) fn service(program: &mut BootProgram, handle: u64) -> Result<(u64, u64), Failure> {
    let inspected = program.session.submit(Submission {
        handle,
        flags: flags::WORLD_SERVICE,
        ..Submission::simple(Opcode::WorldInspect, 0, 0)
    })?;
    Ok((inspected.value, inspected.extra))
}

pub(super) fn usage(program: &mut BootProgram, world: u64) -> Result<(u64, u64), Failure> {
    let inspected = program.handle(Opcode::WorldInspect, world)?;
    Ok((inspected.value, inspected.extra))
}

fn observe(
    program: &mut BootProgram,
    world: u64,
    argument: u64,
    expected: (u64, u64),
) -> Result<(), Failure> {
    if service(program, world)? != (0, 0) {
        return Err(Failure::Child);
    }
    let child = program.spawn(Child {
        world,
        argument,
        stack_pages: STACK_PAGES,
        grants: None,
    })?;
    if program.wait(child)? != expected {
        return Err(Failure::Child);
    }
    Ok(())
}
