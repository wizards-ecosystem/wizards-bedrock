use native_abi::ring::{Opcode, Submission};
use native_abi::witness::behaviour::EVENT_RAISER;
use native_abi::{Call, Rights, wait, witness};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::supervisor::with_world;
use crate::worlds::CHILD_FRAMES;

const GRANT: u64 = 0;
const AGAIN: u64 = 1;

fn open(session: &mut Session) -> Result<u64, Failure> {
    Ok(session.simple(Opcode::EventOpen, 0)?.value)
}

// Sleeps in the ring wait until the count differs from `after`.
fn read(session: &mut Session, after: u64) -> Result<u64, Failure> {
    Ok(session
        .submit(Submission::simple(Opcode::EventRead, 0, after))?
        .value)
}

fn raise(event: u64) -> Result<(), Failure> {
    if witness_rt::call(Call::EventRaise, event) != 0 {
        return Err(Failure::Child);
    }
    Ok(())
}

// The first raise finds this process reading or about to, the second lands before the read.
pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    with_world(program, CHILD_FRAMES, |program, world| {
        let before = read(&mut program.session, 0)?;
        let signalled = crate::event::signal();
        if signalled != before + 1 || read(&mut program.session, before)? != signalled {
            return Err(Failure::Child);
        }
        let event = open(&mut program.session)?;
        let (raiser, channel) = program.spawn_connected(Child {
            world,
            argument: EVENT_RAISER,
            stack_pages: STACK_PAGES,
            grants: None,
        })?;
        handoff::send(
            &mut program.session,
            &mut program.data,
            channel,
            GRANT,
            &[(event, Rights::WRITE)],
        )?;
        let first = read(&mut program.session, signalled)?;
        handoff::send(&mut program.session, &mut program.data, channel, AGAIN, &[])?;
        let ended = program.wait(raiser)?;
        let second = read(&mut program.session, first)?;
        program.handle(Opcode::Close, channel)?;
        if ended != (wait::EXITED, witness::AGREED) || first != signalled + 1 || second != first + 1
        {
            return Err(Failure::Child);
        }
        Ok(())
    })
}

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let [event] = handoff::receive(&mut session, &mut data, channel, GRANT)?;
    raise(event)?;
    let [] = handoff::receive(&mut session, &mut data, channel, AGAIN)?;
    raise(event)
}
