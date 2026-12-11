use native_abi::Rights;
use native_abi::ring::{Completion, Submission, flags, status};

use super::{PendingKind, Process, Queue, answer, memory, refuse, world};
use crate::process::ProcessRef;
use crate::{thread, virtio_pci::driver};

pub(super) fn attach(
    service: &'static driver::Service,
    mut process: Process<'_, '_>,
    submission: Submission,
) -> Completion {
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
    match service.attach(
        owner,
        child,
        local,
        submission.flags & flags::BLOCK_WRITE != 0,
    ) {
        Ok((generation, count)) => Completion {
            extra: count as u64,
            ..answer(token, generation)
        },
        Err(code) => refuse(token, code),
    }
}

pub(super) fn queue(
    service: &driver::Service,
    process: Process<'_, '_>,
    submission: Submission,
) -> Completion {
    let token = submission.token;
    let Some(caller) = caller(&process) else {
        return refuse(token, status::DENIED);
    };
    match service.addresses(
        caller,
        process.here,
        submission.argument,
        submission.length as usize,
        submission.offset,
    ) {
        Ok((outbound, inbound)) => Completion {
            extra: inbound,
            ..answer(token, outbound)
        },
        Err(code) => refuse(token, code),
    }
}

pub(super) fn notify(process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let Some(caller) = caller(&process) else {
        return refuse(token, status::DENIED);
    };
    match driver::BLOCK.notify(caller, submission.argument, submission.length as usize) {
        Ok(sequence) => answer(token, sequence),
        Err(code) => refuse(token, code),
    }
}

pub(super) fn wait(
    queue: &Queue,
    process: Process<'_, '_>,
    submission: Submission,
) -> Option<Completion> {
    let token = submission.token;
    let Some(caller) = caller(&process) else {
        return Some(refuse(token, status::DENIED));
    };
    let generation = submission.argument;
    let after = submission.second;
    let shard = submission.length as usize;
    let (cpu, seen) = match driver::BLOCK.authorized_sequence(caller, generation, shard) {
        Ok(seen) => seen,
        Err(code) => return Some(refuse(token, code)),
    };
    if seen != after {
        return Some(answer(token, seen));
    }
    if !crate::time::is_calibrated() {
        return Some(refuse(token, status::UNAVAILABLE));
    }
    if submission.offset == 0 {
        return Some(refuse(token, status::TIMED_OUT));
    }
    let clock = queue.clock();
    let deadline_ns = clock.to_host_ns(clock.now_ns().saturating_add(submission.offset));
    let pending = PendingKind::VirtioBlockInterrupt {
        generation,
        shard,
        cpu,
        after,
        deadline_ns,
    };
    if queue.pending.lock_leaf().insert(token, pending).is_none() {
        return Some(refuse(token, status::BUSY));
    }
    None
}

pub(super) fn complete_interrupt(
    process: Process<'_, '_>,
    token: u32,
    generation: u64,
    shard: usize,
) -> Completion {
    let Some(caller) = caller(&process) else {
        return refuse(token, status::DENIED);
    };
    match driver::BLOCK.authorized_sequence(caller, generation, shard) {
        Ok((_, sequence)) => answer(token, sequence),
        Err(code) => refuse(token, code),
    }
}

fn caller(process: &Process<'_, '_>) -> Option<ProcessRef> {
    thread::current_process().filter(|caller| caller.world() == process.here.world)
}
