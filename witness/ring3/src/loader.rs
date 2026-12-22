#![no_std]
#![no_main]
#![deny(unsafe_code)]

mod boot_program;
mod spawn;

use native_abi::{wait, witness};
use witness_rt::Entry;

use boot_program::{BootProgram, Child, Failure, STACK_PAGES};

witness_rt::entry!(start);

// The manager of boxes keeps them all, and a message in hand, on its stack.
const SUPERVISOR_STACK_PAGES: u32 = 4 * STACK_PAGES;

fn start(entry: &Entry) -> u64 {
    match launch(entry) {
        Ok(()) => witness::LOADER_AGREED,
        Err(failure) => witness::loader_failure(failure.exit_status()),
    }
}

fn launch(entry: &Entry) -> Result<(), Failure> {
    let mut program = BootProgram::open(entry)?;
    let grants = program.grants;
    let argument = match entry.operand() {
        selected @ (witness::behaviour::SUPERVISOR_BLOCK_BENCH
        | witness::behaviour::SUPERVISOR_E1000E
        | witness::behaviour::SUPERVISOR_NVME
        | witness::behaviour::SUPERVISOR_NETWORK
        | witness::behaviour::SUPERVISOR_NET_BENCH
        | witness::behaviour::SUPERVISOR_CRASH_LOG) => selected,
        _ => witness::behaviour::SUPERVISOR,
    };
    let supervisor = program.spawn(Child {
        world: 0,
        argument,
        stack_pages: SUPERVISOR_STACK_PAGES,
        grants: Some(grants),
    })?;
    let (kind, code) = program.wait(supervisor)?;
    if argument == witness::behaviour::SUPERVISOR_CRASH_LOG {
        return (kind == wait::EXITED && witness::crash_log::is_agreed(code))
            .then_some(())
            .ok_or(Failure::Child);
    }
    if grants.image_store.is_some() {
        return (kind == wait::EXITED && code == witness::image_store::SUPERVISOR_AGREED)
            .then_some(())
            .ok_or(Failure::Child);
    }
    if argument == witness::behaviour::SUPERVISOR_E1000E {
        return (kind == wait::EXITED
            && witness::e1000e::decode_sample(code).is_some_and(|(cpu, _)| cpu == 0))
        .then_some(())
        .ok_or(Failure::Child);
    }
    if argument == witness::behaviour::SUPERVISOR_NETWORK {
        return (kind == wait::EXITED && code == witness::network::SUPERVISOR_AGREED)
            .then_some(())
            .ok_or(Failure::Child);
    }
    if argument == witness::behaviour::SUPERVISOR_NET_BENCH {
        return (kind == wait::EXITED && witness::network::decode_sample(code).is_some())
            .then_some(())
            .ok_or(Failure::Child);
    }
    if kind != wait::EXITED
        || !(matches!(
            code,
            witness::SUPERVISOR_AGREED
                | witness::SUPERVISOR_BLOCK_RESTART_AGREED
                | witness::SUPERVISOR_NO_DIRECTORY
        ) || witness::block_write::Recovery::decode(code).is_some()
            || (matches!(
                argument,
                witness::behaviour::SUPERVISOR_BLOCK_BENCH | witness::behaviour::SUPERVISOR_NVME
            ) && witness::block_bench::decode(code).is_some()))
    {
        return Err(Failure::Child);
    }
    Ok(())
}
