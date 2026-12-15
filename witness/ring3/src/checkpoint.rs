use native_abi::ring::{Opcode, Submission, status};
use native_abi::{Call, wait, witness};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::supervisor::{CHILD_FRAMES_PER_COLOUR, with_world_threads};

const PROCESSES: usize = 4;
const TIMEOUT_NS: u64 = 2_000_000_000;

pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    with_world_threads(
        program,
        CHILD_FRAMES_PER_COLOUR,
        PROCESSES as u32 + 1,
        |program, world| {
            let child = Child {
                world,
                argument: witness::behaviour::CHECKPOINT,
                stack_pages: STACK_PAGES,
                grants: None,
            };
            let mut processes = [0; PROCESSES];
            for process in &mut processes {
                *process = program.spawn(child)?;
            }
            let start = witness_rt::call(Call::Uptime, 0);
            loop {
                match program.handle(Opcode::WorldFreeze, world) {
                    Err(Failure::Refused(_, status::BUSY))
                        if witness_rt::call(Call::Uptime, 0).saturating_sub(start) < TIMEOUT_NS => {
                    }
                    Err(error) => return Err(error),
                    Ok(done) if done.value == PROCESSES as u64 => break,
                    Ok(_) => return Err(Failure::Child),
                }
            }
            if !matches!(
                program.spawn(child),
                Err(Failure::Refused(Opcode::ProcessSpawn, status::BUSY))
            ) {
                return Err(Failure::Child);
            }
            if program.handle(Opcode::WorldResume, world)?.value != PROCESSES as u64 {
                return Err(Failure::Child);
            }
            for process in processes {
                if program.wait(process)? != (wait::EXITED, witness::AGREED) {
                    return Err(Failure::Child);
                }
            }
            Ok(())
        },
    )
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let data = Data::take(entry).ok_or(Failure::Entry)?;
    session.simple(Opcode::Close, entry.bootstrap_handle())?;
    session.submit(Submission::simple(Opcode::Random, 0, 0).bytes(0, 0, 8))?;
    let mut before = [0; 8];
    data.read(0, &mut before);
    let identity = witness_rt::checkpoint();
    let mut after = [0; 8];
    data.read(0, &mut after);
    let echo = session.submit(Submission::simple(
        Opcode::Echo,
        0,
        u64::from_le_bytes(after),
    ))?;
    if identity != 0 || echo.value != u64::from_le_bytes(before) {
        return Err(Failure::Child);
    }
    Ok(witness::AGREED)
}
