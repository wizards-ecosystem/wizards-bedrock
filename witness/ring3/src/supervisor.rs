use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::{ECHO, FAULT};
use native_abi::{directory, wait, witness, world};
use witness_rt::Entry;

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES};

const CHILD_FRAMES_PER_COLOUR: u32 = 128;
const SMALL_FRAMES_PER_COLOUR: u32 = 8;
const INVALID_OPCODE_VECTOR: u64 = 6;

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut program = BootProgram::open(entry)?;
    with_world(&mut program, CHILD_FRAMES_PER_COLOUR, |program, sibling| {
        with_world(program, SMALL_FRAMES_PER_COLOUR, |program, constrained| {
            refuse_overfill(program, constrained, sibling)
        })?;
        observe(program, sibling, ECHO, (wait::EXITED, witness::AGREED))
    })?;
    with_world(&mut program, CHILD_FRAMES_PER_COLOUR, |program, child| {
        observe(
            program,
            child,
            FAULT,
            (wait::FAULTED, INVALID_OPCODE_VECTOR),
        )
    })?;
    let Some(handle) = program.image.directory else {
        return Ok(witness::SUPERVISOR_NO_DIRECTORY);
    };
    list_directory(&mut program, handle)?;
    Ok(witness::SUPERVISOR_AGREED)
}

fn list_directory(program: &mut BootProgram, handle: u64) -> Result<(), Failure> {
    let mut mode = 0;
    let mut bytes = [0; directory::BYTES];
    loop {
        let answer = program.session.submit(Submission {
            flags: mode,
            ..Submission::about(Opcode::ReadDirectory, 0, handle, 0).bytes(
                0,
                0,
                directory::BYTES as u32,
            )
        })?;
        let filled = bytes
            .get_mut(..answer.value as usize)
            .ok_or(Failure::Bootstrap)?;
        program.data.read(0, filled);
        let count = *filled.get(directory::COUNT_AT).ok_or(Failure::Bootstrap)?;
        let mut entries = filled
            .get(directory::ENTRIES_AT..)
            .ok_or(Failure::Bootstrap)?;
        for _ in 0..count {
            let ([length, kind], tail) =
                entries.split_first_chunk::<2>().ok_or(Failure::Bootstrap)?;
            if *length == 0 || *kind & !directory::IS_DIRECTORY != 0 {
                return Err(Failure::Bootstrap);
            }
            entries = tail.get(usize::from(*length)..).ok_or(Failure::Bootstrap)?;
        }
        if !entries.is_empty() {
            return Err(Failure::Bootstrap);
        }
        if filled[directory::FLAGS_AT] & directory::END != 0 {
            return Ok(());
        }
        mode = flags::DIRECTORY_RESUME;
    }
}

fn with_world(
    program: &mut BootProgram,
    frames_per_colour: u32,
    run: impl FnOnce(&mut BootProgram, u64) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let mut request = [0; world::BYTES];
    for (at, value) in [
        (world::offset::VERSION, world::VERSION),
        (world::offset::FRAMES_PER_COLOUR, frames_per_colour),
        (world::offset::THREADS, 1),
        (world::offset::HANDLES, 8),
    ] {
        request[at..][..4].copy_from_slice(&value.to_le_bytes());
    }
    let child = program.request(Opcode::WorldCreate, &request)?.value;
    let result = run(program, child);
    let killed = program.handle(Opcode::WorldKill, child);
    let closed = program.handle(Opcode::Close, child);
    result.and(killed.map(drop)).and(closed.map(drop))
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
        pass_image: false,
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

fn usage(program: &mut BootProgram, world: u64) -> Result<(u64, u64), Failure> {
    let inspected = program.handle(Opcode::WorldInspect, world)?;
    Ok((inspected.value, inspected.extra))
}

fn observe(
    program: &mut BootProgram,
    world: u64,
    argument: u64,
    expected: (u64, u64),
) -> Result<(), Failure> {
    let child = program.spawn(Child {
        world,
        argument,
        stack_pages: STACK_PAGES,
        pass_image: false,
    })?;
    if program.wait(child)? != expected {
        return Err(Failure::Child);
    }
    Ok(())
}
