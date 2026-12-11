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
    let supervisor = program.spawn(Child {
        world: 0,
        argument: witness::behaviour::SUPERVISOR,
        stack_pages: STACK_PAGES,
        pass_image: true,
    })?;
    if program.wait(supervisor)? != (wait::EXITED, witness::SUPERVISOR_AGREED) {
        return Err(Failure::Child);
    }
    Ok(())
}
