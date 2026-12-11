use native_abi::CONSOLE_BYTES;
use native_abi::ring::{Opcode, Submission};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootGrants, Failure, Session};

pub(super) fn write(
    session: &mut Session,
    data: &mut Data,
    handle: u64,
    at: usize,
    text: &[u8],
) -> Result<(), Failure> {
    for chunk in text.chunks(CONSOLE_BYTES) {
        data.write(at, chunk);
        let request = Submission::about(Opcode::WriteConsole, 0, handle, 0).bytes(
            0,
            at as u64,
            chunk.len() as u32,
        );
        if session.submit(request)?.value != chunk.len() as u64 {
            return Err(Failure::Bootstrap);
        }
    }
    Ok(())
}

pub(super) fn run(entry: &Entry) -> Result<(), Failure> {
    let (mut session, mut data, grants) = BootGrants::open(entry)?;
    let input = grants.input.ok_or(Failure::Bootstrap)?;
    let console = grants.console.ok_or(Failure::Bootstrap)?;
    let request = Submission::about(Opcode::ReadInput, 0, input, 0);
    loop {
        let scalar = session.submit(request)?.value;
        let character = u32::try_from(scalar)
            .ok()
            .and_then(char::from_u32)
            .ok_or(Failure::Bootstrap)?;
        let mut bytes = [0; 4];
        write(
            &mut session,
            &mut data,
            console,
            0,
            character.encode_utf8(&mut bytes).as_bytes(),
        )?;
    }
}
