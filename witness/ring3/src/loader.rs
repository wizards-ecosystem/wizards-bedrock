#![no_std]
#![no_main]
#![deny(unsafe_code)]

mod boot_program;

use native_abi::{wait, witness};
use witness_rt::Entry;

use boot_program::{BootProgram, Child, Failure, STACK_PAGES};

witness_rt::entry!(start);

fn start(entry: &Entry) -> u64 {
    match launch(entry) {
        Ok(()) => witness::LOADER_AGREED,
        Err(failure) => failure.exit_status(),
    }
}

fn launch(entry: &Entry) -> Result<(), Failure> {
    let mut program = BootProgram::open(entry)?;
    let grants = program.grants;
    let argument = match entry.operand() {
        selected @ (witness::behaviour::SUPERVISOR_BLOCK_BENCH
        | witness::behaviour::SUPERVISOR_NETWORK) => selected,
        _ => witness::behaviour::SUPERVISOR,
    };
    let supervisor = program.spawn(Child {
        world: 0,
        argument,
        stack_pages: STACK_PAGES,
        grants: Some(grants),
    })?;
    let (kind, code) = program.wait(supervisor)?;
    if argument == witness::behaviour::SUPERVISOR_NETWORK {
        return (kind == wait::EXITED && code == witness::network::SUPERVISOR_AGREED)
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
            || (argument == witness::behaviour::SUPERVISOR_BLOCK_BENCH
                && witness::block_bench::decode(code).is_some()))
    {
        return Err(Failure::Child);
    }
    Ok(())
}
