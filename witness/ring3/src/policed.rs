use ebpf_form::translate;
use extension_form::{Assembler, FormError, Hook, Instruction, Operation, RegisterType, rights};
use native_abi::policy::site;
use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::POLICED;
use native_abi::{Rights, wait, witness};
use witness_rt::{Data, Entry};

use crate::ENDPOINT;
use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::ebpf::{EXIT, Slot, jump_if_equal, set, slot};
use crate::extension_load::{load, refused};
use crate::handoff;
use crate::supervisor::with_world;
use crate::worlds::CHILD_FRAMES;

const GRANT: u64 = 0;
const PROGRAM_BYTES: usize = 256;

const KEPT: Rights = Rights::READ.union(Rights::WRITE);
const BARRED: Rights = Rights::DUPLICATE
    .union(Rights::TRANSFER)
    .union(Rights::EXECUTE);

const LOAD_DOUBLE: u8 = 0x79;
const JUMP_IF_SHARED_BITS: u8 = 0x45;

// The policy of `no_further` in eBPF, which finds the context in r1.
const TWIN: [Slot; 8] = [
    context_word(2, rights::SITE),
    jump_if_equal(2, site::SPAWN, 2),
    context_word(2, rights::ASKED),
    slot(JUMP_IF_SHARED_BITS, 2, 0, 2, BARRED.bits() as i32),
    set(0, rights::ALLOW),
    EXIT,
    set(0, rights::REFUSE),
    EXIT,
];

const fn context_word(to: u8, word: u32) -> Slot {
    slot(LOAD_DOUBLE, to, 1, 8 * word as i16, 0)
}

// Translated at build time, so a twin outside the subset fails the build.
const TRANSLATED: ([u8; PROGRAM_BYTES], usize) = {
    let mut program = [0; PROGRAM_BYTES];
    match translate(TWIN.as_flattened(), Hook::Rights, &mut program) {
        Ok(length) => (program, length),
        Err(_) => panic!("the policy in eBPF does not translate"),
    }
};

// Outside a spawn, no handle comes to be that could be copied, passed on or executed.
fn no_further(program: &mut [u8]) -> Result<usize, FormError> {
    let mut assembler = Assembler::new(program, Hook::Rights);
    let word = assembler.register(RegisterType::Word);
    let other = assembler.register(RegisterType::Word);
    let holds = assembler.register(RegisterType::Flag);
    let equal = Instruction::Binary {
        operation: Operation::Equal,
        to: holds,
        left: word,
        right: other,
    };
    let allow = Instruction::DecideConstant {
        verdict: rights::ALLOW,
    };

    assembler.push(Instruction::Input {
        to: word,
        word: rights::SITE,
    });
    assembler.constant(other, site::SPAWN.into());
    assembler.push(equal);
    assembler.push(Instruction::If { condition: holds });
    assembler.push(allow);
    assembler.push(Instruction::Else);
    assembler.push(Instruction::Input {
        to: word,
        word: rights::ASKED,
    });
    assembler.constant(other, BARRED.bits().into());
    assembler.push(Instruction::Binary {
        operation: Operation::And,
        to: word,
        left: word,
        right: other,
    });
    assembler.constant(other, 0);
    assembler.push(equal);
    assembler.push(Instruction::If { condition: holds });
    assembler.push(allow);
    assembler.push(Instruction::Else);
    assembler.push(Instruction::DecideConstant {
        verdict: rights::REFUSE,
    });
    assembler.push(Instruction::EndIf);
    assembler.push(Instruction::EndIf);
    assembler.finish()
}

fn nothing(program: &mut [u8]) -> Result<usize, FormError> {
    let mut assembler = Assembler::new(program, Hook::Rights);
    assembler.push(Instruction::DecideConstant {
        verdict: rights::REFUSE,
    });
    assembler.finish()
}

fn attach(program: &mut BootProgram, world: u64, extension: u64) -> Result<(), Failure> {
    program
        .session
        .submit(Submission {
            second: extension,
            ..Submission::about(Opcode::ExtensionAttach, 0, world, 0)
        })
        .map(|_| ())
}

const fn child(world: u64) -> Child {
    Child {
        world,
        argument: POLICED,
        stack_pages: STACK_PAGES,
        grants: None,
    }
}

// Each world is retired with the last reference to its policy, which the supervisor gave up first.
pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    let mut policy = [0; PROGRAM_BYTES];
    let length = no_further(&mut policy).map_err(|_| Failure::Image)?;
    refused(
        load(program, &policy[..length - 1]),
        Opcode::ExtensionLoad,
        status::DENIED,
    )?;
    let (twin, twin_length) = TRANSLATED;
    for policy in [&policy[..length], &twin[..twin_length]] {
        with_world(program, CHILD_FRAMES, |program, world| {
            let extension = load(program, policy)?;
            attach(program, world, extension)?;
            refused(
                attach(program, world, extension),
                Opcode::ExtensionAttach,
                status::DENIED,
            )?;
            program.handle(Opcode::Close, extension)?;
            refused(
                program.handle(Opcode::WorldSnapshot, world),
                Opcode::WorldSnapshot,
                status::DENIED,
            )?;
            keep(program, world)
        })?;
    }
    let length = nothing(&mut policy).map_err(|_| Failure::Image)?;
    with_world(program, CHILD_FRAMES, |program, world| {
        let extension = load(program, &policy[..length])?;
        attach(program, world, extension)?;
        program.handle(Opcode::Close, extension)?;
        refused(
            program.spawn_connected(child(world)),
            Opcode::ProcessSpawn,
            status::DENIED,
        )
    })
}

// The world's policy binds a sender outside it, whose handle stays with it on a refusal.
fn keep(program: &mut BootProgram, world: u64) -> Result<(), Failure> {
    let (process, channel) = program.spawn_connected(child(world))?;
    let event = program.session.simple(Opcode::EventOpen, 0)?.value;
    let mut send = |rights| {
        handoff::send(
            &mut program.session,
            &mut program.data,
            channel,
            GRANT,
            &[(event, rights)],
        )
    };
    refused(
        send(Rights::TRANSFER.union(Rights::WRITE)),
        Opcode::ChannelWrite,
        status::DENIED,
    )?;
    send(Rights::WRITE)?;
    let ended = program.wait(process)?;
    program.handle(Opcode::Close, channel)?;
    if ended != (wait::EXITED, witness::AGREED) {
        return Err(Failure::Child);
    }
    Ok(())
}

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let [_event] = handoff::receive(&mut session, &mut data, entry.bootstrap_handle(), GRANT)?;

    let own = session.simple(Opcode::EventOpen, 0)?.value;
    let mut duplicate = |rights: Rights| {
        session.submit(Submission::about(
            Opcode::Duplicate,
            0,
            own,
            rights.bits().into(),
        ))
    };
    refused(
        duplicate(Rights::WRITE.union(Rights::DUPLICATE)),
        Opcode::Duplicate,
        status::DENIED,
    )?;
    duplicate(Rights::WRITE)?;

    let pair = session.simple(Opcode::ChannelCreate, 0)?;
    let moved = session.simple(Opcode::ChannelCreate, 0)?.value;
    refused(
        handoff::send(
            &mut session,
            &mut data,
            pair.value,
            GRANT,
            &[(moved, ENDPOINT)],
        ),
        Opcode::ChannelWrite,
        status::DENIED,
    )?;
    handoff::send(&mut session, &mut data, pair.value, GRANT, &[(moved, KEPT)])?;
    let [_moved] = handoff::receive(&mut session, &mut data, pair.extra, GRANT)?;

    // The write left a message in the buffer, which a call can send as it is.
    handoff::send(&mut session, &mut data, pair.value, GRANT, &[])?;
    refused(
        session.submit(Submission::about(
            Opcode::ChannelCall,
            0,
            pair.value,
            u64::MAX,
        )),
        Opcode::ChannelCall,
        status::DENIED,
    )?;

    session.simple(Opcode::Close, own)?;
    let memory = session.memory(1)?;
    let seal = Submission {
        handle: memory,
        flags: flags::SEAL_READ,
        ..Submission::simple(Opcode::MemorySeal, 0, 0)
    };
    refused(session.submit(seal), Opcode::MemorySeal, status::DENIED)?;
    session.simple(Opcode::Close, memory)?;
    Ok(())
}
