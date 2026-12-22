use extension_form::MAX_PROGRAM_BYTES;
use native_abi::ring::{Completion, Submission, status};

use super::{Process, Queue, answer, memory, refuse};
use crate::extension;
use crate::object::ObjectRef;

pub(super) fn load(
    queue: &Queue,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Completion {
    let token = submission.token;
    let Ok(reservation) = process.table_ref.reserve_slot() else {
        return refuse(token, status::NO_HANDLE_SLOT);
    };
    let quota = match memory::code_quota(&mut process, submission.handle) {
        Ok(quota) => quota,
        Err(code) => return refuse(token, code),
    };
    // The one read of bytes that ring 3 may still be writing.
    let mut program = [0; MAX_PROGRAM_BYTES];
    let Some(length) = queue.read_data(&submission, &mut program) else {
        return refuse(token, status::BAD_BUFFER);
    };
    let loaded = extension::load(process.context, process.world, quota, &program[..length]);
    let object = match loaded {
        Ok(local) => ObjectRef::Extension(local),
        Err(code) => return refuse(token, code),
    };
    match reservation.install(
        process.context,
        object,
        extension::RIGHTS,
        extension::RIGHTS,
    ) {
        Ok(handle) => answer(token, handle),
        Err(_) => {
            object.release(process.world);
            refuse(token, status::BAD_HANDLE)
        }
    }
}
