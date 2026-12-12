use core::sync::atomic::{AtomicU64, Ordering};

use native_abi::ring::{Opcode, Submission, status};
use native_abi::witness::behaviour::PRIVATE_PAGE;
use native_abi::{wait, witness};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::supervisor::{CHILD_FRAMES_PER_COLOUR, usage, with_world};

const READ: u64 = 1;
const WRITE: u64 = 2;
const UNMAP: u64 = 3;
const FINISH: u64 = 4;
const INITIAL: u64 = 0x8b2d_4357_6a19_c1e4;
const CHANGED: u64 = INITIAL ^ u64::MAX;

#[used]
static COPY_ON_WRITE_INITIALIZER: AtomicU64 = AtomicU64::new(INITIAL);

pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    let child = |world| Child {
        world,
        argument: PRIVATE_PAGE,
        stack_pages: STACK_PAGES,
        grants: None,
    };
    match program.spawn_with_initializer(child(0), true) {
        Err(Failure::Refused(Opcode::ProcessSpawn, status::DENIED)) => {}
        Err(error) => return Err(error),
        Ok((process, channel)) => {
            program.handle(Opcode::Close, channel)?;
            program.wait(process)?;
            return Err(Failure::Child);
        }
    }
    with_world(program, CHILD_FRAMES_PER_COLOUR, |program, first| {
        with_world(program, CHILD_FRAMES_PER_COLOUR, |program, second| {
            let writer = program.spawn_connected(child(first))?;
            let reader = program.spawn_connected(child(second))?;
            for channel in [writer.1, reader.1] {
                handoff::receive::<0>(&mut program.session, &mut program.data, channel, INITIAL)?;
            }
            let (_, writer_before) = usage(program, first)?;
            let (_, reader_before) = usage(program, second)?;
            exchange(program, writer.1, WRITE, CHANGED)?;
            exchange(program, reader.1, READ, INITIAL)?;
            let (_, writer_after) = usage(program, first)?;
            let (_, reader_after) = usage(program, second)?;
            if writer_before.checked_add(1) != Some(writer_after) || reader_before != reader_after {
                return Err(Failure::Child);
            }
            exchange(program, writer.1, UNMAP, UNMAP)?;
            exchange(program, reader.1, READ, INITIAL)?;
            if usage(program, first)?.1 > writer_before {
                return Err(Failure::Child);
            }
            for (process, channel) in [writer, reader] {
                handoff::send(
                    &mut program.session,
                    &mut program.data,
                    channel,
                    FINISH,
                    &[],
                )?;
                if program.wait(process)? != (wait::EXITED, witness::AGREED) {
                    return Err(Failure::Child);
                }
                program.handle(Opcode::Close, channel)?;
            }
            Ok(())
        })
    })
}

fn exchange(
    program: &mut BootProgram,
    channel: u64,
    command: u64,
    expected: u64,
) -> Result<(), Failure> {
    handoff::send(
        &mut program.session,
        &mut program.data,
        channel,
        command,
        &[],
    )?;
    handoff::receive::<0>(&mut program.session, &mut program.data, channel, expected)?;
    Ok(())
}

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let initial = COPY_ON_WRITE_INITIALIZER.load(Ordering::Relaxed);
    handoff::send(&mut session, &mut data, channel, initial, &[])?;
    loop {
        let (command, []) = handoff::read(&mut session, &mut data, channel)?;
        let response = match command {
            READ => COPY_ON_WRITE_INITIALIZER.load(Ordering::Relaxed),
            WRITE => {
                COPY_ON_WRITE_INITIALIZER.store(CHANGED, Ordering::Relaxed);
                COPY_ON_WRITE_INITIALIZER.load(Ordering::Relaxed)
            }
            UNMAP => {
                let at = core::ptr::from_ref(&COPY_ON_WRITE_INITIALIZER) as u64
                    & !(native_abi::PAGE_BYTES as u64 - 1);
                let request = Submission {
                    argument: at,
                    length: 1,
                    ..Submission::simple(Opcode::Unmap, 0, 0)
                };
                session.submit(request)?;
                if !matches!(
                    session.submit(request),
                    Err(Failure::Refused(Opcode::Unmap, status::NOT_FOUND))
                ) {
                    return Err(Failure::Child);
                }
                UNMAP
            }
            FINISH => return Ok(()),
            _ => return Err(Failure::Child),
        };
        handoff::send(&mut session, &mut data, channel, response, &[])?;
    }
}
