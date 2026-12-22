use native_abi::PAGE_BYTES;
use native_abi::replay::LOG_BYTES;
use native_abi::ring::{Opcode, Submission, flags, status};
use witness_rt::SharedMemory;

use crate::boot_program::{BootProgram, Child, Failure};
use crate::recording::{Finish, finish, freeze};
use crate::worlds::{create_world, retire_world};

// The room the kernel keeps for its largest turn. A stream that is not to wrap needs pages beyond.
pub(super) const TURN_PAGES: u32 = LOG_BYTES.div_ceil(PAGE_BYTES) as u32;

pub(super) enum Stop<R> {
    Failed(Failure),
    Found(R),
}

impl<R> From<Failure> for Stop<R> {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

pub(super) struct Log {
    pub(super) memory: u64,
    pub(super) bytes: SharedMemory,
}

impl Log {
    // Each log of a program has an index of its own and the same number of pages.
    pub(super) fn open(
        program: &mut BootProgram,
        index: u32,
        stream_pages: u32,
    ) -> Result<Self, Failure> {
        let pages = TURN_PAGES + stream_pages;
        let span = pages as usize * PAGE_BYTES;
        let base = SharedMemory::WINDOW.start + u64::from(index) * span as u64;
        let bytes = SharedMemory::mapped(base, span).ok_or(Failure::Child)?;
        let memory = program.session.memory(pages)?;
        program
            .session
            .map(0, memory, base, pages, flags::MAP_WRITE)?;
        Ok(Self { memory, bytes })
    }
}

pub(super) struct Run {
    pub(super) world: u64,
    pub(super) log: u64,
    pub(super) process: u64,
}

pub(super) struct Ended {
    pub(super) log: Finish,
    pub(super) ending: (u64, u64),
}

impl Ended {
    // Whether a replay read the whole log of `recorded`, agreed with all of it and ended the same.
    pub(super) fn repeats(&self, recorded: &Self) -> bool {
        self.log.check == 0
            && self.log.record == recorded.log.record
            && self.log.bytes == recorded.log.bytes
            && self.ending == recorded.ending
    }
}

#[derive(Clone, Copy)]
pub(super) struct Shape {
    pub(super) frames: u32,
    pub(super) argument: u64,
    pub(super) stack_pages: u32,
}

// Runs `check` on a snapshot of a program that waits at its first checkpoint.
pub(super) fn parked<R>(
    program: &mut BootProgram,
    shape: Shape,
    check: impl FnOnce(&mut BootProgram, u64) -> Result<(), Stop<R>>,
) -> Result<(), Stop<R>> {
    let snapshot = snapshot(program, shape)?;
    check(program, snapshot)?;
    program.handle(Opcode::Close, snapshot)?;
    Ok(())
}

pub(super) fn snapshot(program: &mut BootProgram, shape: Shape) -> Result<u64, Failure> {
    let world = create_world(program, shape.frames, 1)?;
    let process = program.spawn(Child {
        world,
        argument: shape.argument,
        stack_pages: shape.stack_pages,
        grants: None,
    })?;
    freeze(program, world, 1)?;
    let snapshot = program.handle(Opcode::WorldSnapshot, world)?.value;
    program.handle(Opcode::Close, process)?;
    retire_world(program, world)?;
    Ok(snapshot)
}

pub(super) fn start(
    program: &mut BootProgram,
    snapshot: u64,
    log: &Log,
    endpoint: u64,
    direction: u64,
) -> Result<Run, Failure> {
    let started = program.session.submit(Submission {
        second: endpoint,
        flags: direction,
        ..Submission::about(Opcode::WorldRecord, 0, snapshot, log.memory)
    })?;
    let process = program.handle(Opcode::WorldProcess, started.value)?.value;
    Ok(Run {
        world: started.value,
        log: started.extra,
        process,
    })
}

// A replay with the log up to `length` in hand from its first instruction.
pub(super) fn replay_from(
    program: &mut BootProgram,
    snapshot: u64,
    log: &Log,
    length: u64,
) -> Result<Run, Failure> {
    let run = start(program, snapshot, log, 0, flags::REPLAY)?;
    program
        .session
        .submit(Submission::about(Opcode::LogAdvance, 0, run.log, length))?;
    Ok(run)
}

pub(super) fn end(program: &mut BootProgram, run: Run, position: u64) -> Result<Ended, Failure> {
    let log = finish(&mut program.session, run.log, position)?;
    let ending = program.wait(run.process)?;
    // A replay that stopped took its world with it.
    match program.handle(Opcode::WorldKill, run.world) {
        Ok(_) | Err(Failure::Refused(_, status::DEAD)) => {}
        Err(failure) => return Err(failure),
    }
    program.handle(Opcode::Close, run.world)?;
    program.handle(Opcode::Close, run.log)?;
    Ok(Ended { log, ending })
}
