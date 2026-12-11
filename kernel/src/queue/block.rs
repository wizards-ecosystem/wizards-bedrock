use native_abi::Rights;
use native_abi::ring::{Completion, Submission, status};

use super::{Process, answer, memory, refuse, world};
use crate::{thread, virtio_pci::driver};

pub(super) fn attach(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let owner = process.here.world;
    if crate::world::root() != Some(owner) {
        return refuse(token, status::DENIED);
    }
    let child = match world::resolve(&mut process, submission.handle, Rights::KILL) {
        Ok(child) if child != owner => child,
        Ok(_) => return refuse(token, status::DENIED),
        Err(code) => return refuse(token, code),
    };
    let rights = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
    let local = match memory::resolve(&mut process, submission.second, rights) {
        Ok(local) => local,
        Err(code) => return refuse(token, code),
    };
    match driver::attach(owner, child, local) {
        Ok(generation) => answer(token, generation),
        Err(code) => refuse(token, code),
    }
}

pub(super) fn queue(process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let Some(caller) =
        thread::current_process().filter(|caller| caller.world() == process.here.world)
    else {
        return refuse(token, status::DENIED);
    };
    match driver::addresses(caller, submission.argument) {
        Ok((outbound, inbound)) => Completion {
            extra: inbound,
            ..answer(token, outbound)
        },
        Err(code) => refuse(token, code),
    }
}

pub(super) fn notify(process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let Some(caller) =
        thread::current_process().filter(|caller| caller.world() == process.here.world)
    else {
        return refuse(token, status::DENIED);
    };
    match driver::notify(caller, submission.argument) {
        Ok(()) => answer(token, 0),
        Err(code) => refuse(token, code),
    }
}
