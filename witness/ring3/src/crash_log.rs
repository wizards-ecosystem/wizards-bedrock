use bedrock_sha256::Hasher;
use native_abi::crash_log::TEXT_AT;
use native_abi::ring::{Opcode, Submission};
use native_abi::{CONSOLE_BYTES, PAGE_BYTES};
use witness_rt::Data;

use crate::boot_program::{BootProgram, Failure};
use crate::terminal::Console;

const MAPPED: u64 = 0x4000_0000;

// Prints the text of an earlier boot's panic if there is a console, and returns its SHA-256.
pub(super) fn show(program: &mut BootProgram, object: u64) -> Result<[u8; 32], Failure> {
    let mut length = [0; TEXT_AT];
    program.session.map(0, object, MAPPED, 1, 0)?;
    Data::mapped(MAPPED).read(0, &mut length);
    unmap(program, 1)?;
    let end = usize::try_from(u64::from_le_bytes(length))
        .ok()
        .and_then(|length| length.checked_add(TEXT_AT))
        .ok_or(Failure::Bootstrap)?;
    let pages = u32::try_from(end.div_ceil(PAGE_BYTES)).map_err(|_| Failure::Bootstrap)?;

    program.session.map(0, object, MAPPED, pages, 0)?;
    let mut hasher = Hasher::new();
    print(program, "An earlier boot ended in a kernel panic:\n")?;
    let mut at = TEXT_AT;
    while at < end {
        let mut chunk = [0; CONSOLE_BYTES];
        let within = at % PAGE_BYTES;
        let count = (end - at).min(CONSOLE_BYTES).min(PAGE_BYTES - within);
        let chunk = &mut chunk[..count];
        Data::mapped(MAPPED + (at - within) as u64).read(within, chunk);
        hasher.update(chunk).map_err(|_| Failure::Bootstrap)?;
        print(
            program,
            core::str::from_utf8(chunk).map_err(|_| Failure::Bootstrap)?,
        )?;
        at += count;
    }
    print(program, "\n")?;
    unmap(program, pages)?;
    program.handle(Opcode::Close, object)?;
    Ok(hasher.finish())
}

fn print(program: &mut BootProgram, text: &str) -> Result<(), Failure> {
    match program.grants.console {
        Some(console) => Console(console).write(&mut program.session, &mut program.data, text),
        None => Ok(()),
    }
}

fn unmap(program: &mut BootProgram, pages: u32) -> Result<(), Failure> {
    program
        .session
        .submit(Submission {
            argument: MAPPED,
            length: pages,
            ..Submission::simple(Opcode::Unmap, 0, 0)
        })
        .map(drop)
}
