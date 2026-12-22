use native_abi::Rights;
use native_abi::ring::{Completion, Submission, status};
use world_tree::NodeRef;

use super::{Local, MemoryObject, PendingKind, Process, Queue, answer, memory, refuse, world};
use crate::passthrough;
use crate::world::{recording, registry};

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
    let (owner, target) = match child(&mut process, submission) {
        Ok(worlds) => worlds,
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

pub(super) fn grant(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    match child(&mut process, submission).and_then(|(_, target)| passthrough::grant(target)) {
        Ok((generation, identity)) => Completion {
            extra: identity,
            ..answer(token, generation)
        },
        Err(code) => refuse(token, code),
    }
}

pub(super) fn message(
    queue: &Queue,
    process: Process<'_, '_>,
    submission: Submission,
) -> Option<Completion> {
    let token = submission.token;
    let generation = submission.argument;
    if !passthrough::is_granted(process.here.world, generation) {
        return Some(refuse(token, status::DENIED));
    }
    let pending = PendingKind::DeviceMessage { generation };
    if queue.pending.lock_leaf().insert(token, pending).is_none() {
        return Some(refuse(token, status::BUSY));
    }
    None
}

// Only the root world hands out devices, and only to a world it may kill.
pub(super) fn child(
    process: &mut Process<'_, '_>,
    submission: Submission,
) -> Result<(NodeRef, NodeRef), u32> {
    let owner = process.here.world;
    if crate::world::root() != Some(owner) {
        return Err(status::DENIED);
    }
    match world::resolve(process, submission.handle, Rights::KILL)? {
        child if child != owner => {
            let world = registry::hold(child).ok_or(status::DEAD)?;
            if !recording::admits_authority(&world) {
                return Err(status::DENIED);
            }
            Ok((owner, child))
        }
        _ => Err(status::DENIED),
    }
}
