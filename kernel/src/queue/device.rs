use native_abi::Rights;
use native_abi::ring::{Completion, Submission, status};
use world_tree::NodeRef;

use super::{Local, MemoryObject, Process, answer, memory, refuse, world};

pub(super) struct Grant {
    pub(super) owner: NodeRef,
    pub(super) target: NodeRef,
    pub(super) memory: Local<MemoryObject>,
}

pub(super) fn attach(
    mut process: Process<'_, '_>,
    submission: Submission,
    bind: impl FnOnce(Grant) -> Result<(u64, u64), u32>,
) -> Completion {
    let token = submission.token;
    let owner = process.here.world;
    if crate::world::root() != Some(owner) {
        return refuse(token, status::DENIED);
    }
    let target = match world::resolve(&mut process, submission.handle, Rights::KILL) {
        Ok(child) if child != owner => child,
        Ok(_) => return refuse(token, status::DENIED),
        Err(code) => return refuse(token, code),
    };
    let rights = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
    let memory = match memory::resolve(&mut process, submission.second, rights) {
        Ok(memory) => memory,
        Err(code) => return refuse(token, code),
    };
    match bind(Grant {
        owner,
        target,
        memory,
    }) {
        Ok((generation, extra)) => Completion {
            extra,
            ..answer(token, generation)
        },
        Err(code) => refuse(token, code),
    }
}
