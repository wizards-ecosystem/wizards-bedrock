use native_abi::directory;
use native_abi::ring::{Opcode, Submission, flags};
use witness_rt::Data;

use crate::boot_program::{Failure, Session};

pub(super) fn list(
    session: &mut Session,
    data: &mut Data,
    handle: u64,
    mut visit: impl FnMut(&mut Session, &mut Data, &[u8], bool) -> Result<(), Failure>,
) -> Result<(), Failure> {
    let mut mode = 0;
    let mut bytes = [0; directory::BYTES];
    loop {
        if mode == flags::DIRECTORY_RESUME {
            data.write(0, &bytes[..directory::COOKIE_BYTES]);
        }
        let answer = session.submit(Submission {
            flags: mode,
            ..Submission::about(Opcode::ReadDirectory, 0, handle, 0).bytes(
                0,
                0,
                directory::BYTES as u32,
            )
        })?;
        let filled = bytes
            .get_mut(..answer.value as usize)
            .ok_or(Failure::Bootstrap)?;
        data.read(0, filled);
        let count = *filled.get(directory::COUNT_AT).ok_or(Failure::Bootstrap)?;
        let mut entries = filled
            .get(directory::ENTRIES_AT..)
            .ok_or(Failure::Bootstrap)?;
        for _ in 0..count {
            let ([length, kind], tail) =
                entries.split_first_chunk::<2>().ok_or(Failure::Bootstrap)?;
            if *length == 0 || *kind & !directory::IS_DIRECTORY != 0 {
                return Err(Failure::Bootstrap);
            }
            let (name, rest) = tail
                .split_at_checked(usize::from(*length))
                .ok_or(Failure::Bootstrap)?;
            visit(session, data, name, *kind == directory::IS_DIRECTORY)?;
            entries = rest;
        }
        let page_flags = filled[directory::FLAGS_AT];
        if !entries.is_empty() || page_flags & !directory::END != 0 {
            return Err(Failure::Bootstrap);
        }
        if page_flags & directory::END != 0 {
            return Ok(());
        }
        mode = flags::DIRECTORY_RESUME;
    }
}
