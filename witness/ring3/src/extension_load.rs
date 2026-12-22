use extension_form::{Assembler, Hook, Instruction, rights};
use native_abi::ring::{Opcode, Submission, status};

use crate::boot_program::{BootProgram, Failure};

const PLACES: usize = 8;

fn load(program: &mut BootProgram, policy: &[u8]) -> Result<u64, Failure> {
    let quota = program.grants.quota.ok_or(Failure::Bootstrap)?;
    program.data.write(0, policy);
    let request = Submission::about(Opcode::ExtensionLoad, 0, quota, 0);
    let length = u32::try_from(policy.len()).map_err(|_| Failure::Image)?;
    Ok(program.session.submit(request.bytes(0, 0, length))?.value)
}

fn refused(loaded: Result<u64, Failure>, code: u32) -> Result<(), Failure> {
    match loaded {
        Err(Failure::Refused(Opcode::ExtensionLoad, found)) if found == code => Ok(()),
        Err(failure) => Err(failure),
        Ok(_) => Err(Failure::Child),
    }
}

// The second round needs every place the first one closed.
pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    let mut policy = [0; 64];
    let mut assembler = Assembler::new(&mut policy, Hook::Rights);
    assembler.push(Instruction::DecideConstant {
        verdict: rights::ALLOW,
    });
    let length = assembler.finish().map_err(|_| Failure::Image)?;
    let policy = &policy[..length];
    refused(load(program, &policy[..length - 1]), status::DENIED)?;
    for _ in 0..2 {
        let mut loaded = [0; PLACES];
        for extension in &mut loaded {
            *extension = load(program, policy)?;
        }
        refused(load(program, policy), status::LIMIT)?;
        for extension in loaded {
            program.handle(Opcode::Close, extension)?;
        }
    }
    Ok(())
}
