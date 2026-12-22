use extension_form::MAX_PROGRAM_BYTES;
use native_abi::Rights;
use native_abi::ring::{Completion, Submission, status};

use super::{Process, Queue, answer, memory, refuse, unresolved, world};
use crate::extension::{self, Policy};
use crate::object::ObjectRef;
use crate::policy::Allowed;
use crate::world::registry;

// `WRITE` on a quota is what lets its pages hold code for ring 0. A world granted pages has none.
const KERNEL_CODE: Rights = Rights::MODIFY.union(Rights::WRITE);

pub(super) fn load(
    queue: &Queue,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Completion {
    let token = submission.token;
    let Ok(reservation) = process.table_ref.reserve_slot() else {
        return refuse(token, status::NO_HANDLE_SLOT);
    };
    let quota = match memory::code_quota(&mut process, submission.handle, KERNEL_CODE) {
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
    match reservation.install(process.context, object, Allowed::minted(extension::RIGHTS)) {
        Ok(handle) => answer(token, handle),
        Err(_) => {
            object.release(process.world);
            refuse(token, status::BAD_HANDLE)
        }
    }
}

// The code stays in the caller's world, which ends only after every descendant has let go of it.
pub(super) fn attach(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let target = match world::resolve(&mut process, submission.handle, Rights::KILL) {
        Ok(target) => target,
        Err(code) => return refuse(token, code),
    };
    let local = match process.table.resolve(process.context, submission.second) {
        Ok((ObjectRef::Extension(local), rights)) if rights.contains(Rights::WRITE) => local,
        Ok(_) => return refuse(token, status::DENIED),
        Err(error) => return refuse(token, unresolved(error)),
    };
    if registry::state(target).is_none() {
        return refuse(token, status::DEAD);
    }
    if target == process.here.world || !process.world.governs(target) {
        return refuse(token, status::DENIED);
    }
    match Policy::new(process.world, local).and_then(|policy| registry::police(target, policy)) {
        Ok(()) => answer(token, 0),
        Err(code) => refuse(token, code),
    }
}
