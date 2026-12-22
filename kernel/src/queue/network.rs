use native_abi::Rights;
use native_abi::ring::{Completion, Submission, flags, status};
use virtio::net::Direction;
use world_tree::NodeRef;

use super::{
    PendingKind, Process, Queue, QueueRef, answer, device, refuse, unresolved, virtio as block,
};
use crate::e1000e;
use crate::handle::Table;
use crate::object::ObjectRef;
use crate::policy::Allowed;
use crate::process::ProcessRef;
use crate::thread::{self, ThreadContext};
use crate::virtio_pci::driver::{NETWORK, SEQUENCE_MASK};

const RIGHTS: Rights = Rights::TRANSFER.union(Rights::READ).union(Rights::WRITE);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Nic {
    Virtio,
    E1000e,
}

impl Nic {
    pub(super) const fn from_flags(flags: u64) -> Option<Self> {
        match flags {
            flags::NETWORK_SHARD => Some(Self::Virtio),
            flags::E1000E_SHARD => Some(Self::E1000e),
            _ => None,
        }
    }
}

// One receive and transmit pair of a card, under one generation of its loan.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct NetworkQueue {
    nic: Nic,
    shard: u8,
    generation: u64,
}

impl NetworkQueue {
    pub(crate) fn to_words(self) -> [u64; 2] {
        [
            u64::from(self.shard) << 1 | u64::from(self.nic == Nic::E1000e),
            self.generation,
        ]
    }

    pub(crate) fn from_words([pair, generation]: [u64; 2]) -> Self {
        Self {
            nic: if pair & 1 == 0 {
                Nic::Virtio
            } else {
                Nic::E1000e
            },
            shard: (pair >> 1) as u8,
            generation,
        }
    }

    fn open(nic: Nic, target: NodeRef, generation: u64, shard: u32) -> Result<Self, u32> {
        let shard = u8::try_from(shard).map_err(|_| status::BAD_HANDLE)?;
        match nic {
            Nic::Virtio => NETWORK.open_pair(target, generation, usize::from(shard))?,
            Nic::E1000e => e1000e::open_pair(target, generation, usize::from(shard))?,
        }
        Ok(Self {
            nic,
            shard,
            generation,
        })
    }

    fn addresses(self, process: ProcessRef, ring: QueueRef, pair: u64) -> Result<(u64, u64), u32> {
        match self.nic {
            Nic::Virtio => {
                NETWORK.addresses(process, ring, self.generation, self.shard.into(), pair)
            }
            Nic::E1000e => e1000e::addresses(process, self.generation, pair),
        }
    }

    pub(super) fn processor(self, process: ProcessRef) -> Result<usize, u32> {
        match self.nic {
            Nic::Virtio => NETWORK.processor(process, self.generation, self.shard.into()),
            Nic::E1000e => e1000e::processor(process, self.generation),
        }
    }

    // The next interrupt after `after` wakes `ring`; the sequence returned was read after that held.
    fn arm(self, process: ProcessRef, ring: QueueRef, after: u64) -> Result<(usize, u64), u32> {
        match self.nic {
            Nic::Virtio => NETWORK.arm(process, ring, self.generation, self.shard.into(), after),
            Nic::E1000e => e1000e::arm(process, ring, self.generation, after),
        }
    }

    pub(super) fn sequence(self, cpu: usize) -> u64 {
        match self.nic {
            Nic::Virtio => NETWORK.interrupt_sequence(cpu) & SEQUENCE_MASK,
            Nic::E1000e => e1000e::interrupt_sequence(),
        }
    }

    fn authorized_sequence(self, process: ProcessRef) -> Result<u64, u32> {
        let index = 2 * usize::from(self.shard);
        match self.nic {
            Nic::Virtio => NETWORK
                .authorized_sequence(process, self.generation, index)
                .map(|(_, sequence)| sequence & SEQUENCE_MASK),
            Nic::E1000e => e1000e::authorized_sequence(process, self.generation),
        }
    }
}

// Lets a thread in `RingWait` learn of the pair's next interrupt, or of the end of its loan.
pub(super) fn interrupt(
    queue: &Queue,
    process: Process<'_, '_>,
    submission: Submission,
) -> Option<Completion> {
    let token = submission.token;
    let after = submission.second;
    let Some(caller) = block::caller(&process) else {
        return Some(refuse(token, status::DENIED));
    };
    let armed = resolve(
        process.context,
        process.table,
        submission.handle,
        None,
        Rights::READ,
    )
    .and_then(|pair| Ok((pair, pair.arm(caller, process.here, after)?)));
    let (pair, (cpu, seen)) = match armed {
        Ok(armed) => armed,
        Err(code) => return Some(refuse(token, code)),
    };
    if seen != after {
        return Some(answer(token, seen));
    }
    let pending = PendingKind::NetworkInterrupt {
        queue: pair,
        cpu,
        after,
    };
    if queue.pending.lock_leaf().insert(token, pending).is_none() {
        return Some(refuse(token, status::NO_ROOM));
    }
    None
}

pub(super) fn complete_interrupt(
    process: Process<'_, '_>,
    token: u32,
    queue: NetworkQueue,
) -> Completion {
    let Some(caller) = block::caller(&process) else {
        return refuse(token, status::DENIED);
    };
    match queue.authorized_sequence(caller) {
        Ok(sequence) => answer(token, sequence),
        Err(code) => refuse(token, code),
    }
}

// The pair a handle names, once it is one of `nic`, if given, and carries `wanted`.
pub(super) fn resolve(
    context: &mut ThreadContext,
    table: &Table,
    handle: u64,
    nic: Option<Nic>,
    wanted: Rights,
) -> Result<NetworkQueue, u32> {
    match table.resolve(context, handle) {
        Ok((ObjectRef::NetworkQueue(queue), rights))
            if nic.is_none_or(|nic| queue.nic == nic) && rights.contains(wanted) =>
        {
            Ok(queue)
        }
        Ok(_) => Err(status::DENIED),
        Err(error) => Err(unresolved(error)),
    }
}

pub(super) fn open(mut process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let Some(nic) = Nic::from_flags(submission.flags) else {
        return refuse(token, status::DENIED);
    };
    let (_, target) = match device::child(&mut process, submission) {
        Ok(worlds) => worlds,
        Err(code) => return refuse(token, code),
    };
    let Ok(reservation) = process.table_ref.reserve_slot() else {
        return refuse(token, status::NO_HANDLE_SLOT);
    };
    let queue = match NetworkQueue::open(nic, target, submission.argument, submission.length) {
        Ok(queue) => ObjectRef::NetworkQueue(queue),
        Err(code) => return refuse(token, code),
    };
    match reservation.install(process.context, queue, Allowed::minted(RIGHTS)) {
        Ok(handle) => answer(token, handle),
        Err(_) => refuse(token, status::BAD_HANDLE),
    }
}

pub(super) fn addresses(nic: Nic, process: Process<'_, '_>, submission: Submission) -> Completion {
    let token = submission.token;
    let Some(caller) = block::caller(&process) else {
        return refuse(token, status::DENIED);
    };
    let pair = resolve(
        process.context,
        process.table,
        submission.handle,
        Some(nic),
        Rights::READ,
    )
    .and_then(|queue| queue.addresses(caller, process.here, submission.offset));
    match pair {
        Ok((outbound, inbound)) => Completion {
            extra: inbound,
            ..answer(token, outbound)
        },
        Err(code) => refuse(token, code),
    }
}

// The calls below resolve the handle once; a wait then rechecks the loan each time it wakes.
fn held(
    context: &mut ThreadContext,
    handle: u64,
    nic: Nic,
    wanted: Rights,
) -> Result<(ProcessRef, NetworkQueue), u32> {
    let caller = thread::current_process().ok_or(status::DENIED)?;
    let (_, process) = caller.hold().ok_or(status::DEAD)?;
    let (_, table) = process.objects().table.hold().ok_or(status::DEAD)?;
    Ok((caller, resolve(context, &table, handle, Some(nic), wanted)?))
}

pub(crate) fn notify(context: &mut ThreadContext, handle: u64, side: u64) -> Result<u64, u32> {
    const RECEIVE: u64 = Direction::Receive as u64;
    const TRANSMIT: u64 = Direction::Transmit as u64;
    let wanted = match side {
        RECEIVE => Rights::READ,
        TRANSMIT => Rights::WRITE,
        _ => return Err(status::BAD_HANDLE),
    };
    let (caller, queue) = held(context, handle, Nic::Virtio, wanted)?;
    NETWORK
        .notify(
            caller,
            queue.generation,
            2 * usize::from(queue.shard) + side as usize,
        )
        .map(|sequence| sequence & SEQUENCE_MASK)
}

pub(crate) fn wait(
    context: &mut ThreadContext,
    handle: u64,
    after: u64,
    deadline: u64,
) -> Result<u64, u32> {
    let (caller, queue) = held(context, handle, Nic::Virtio, Rights::READ)?;
    let index = 2 * usize::from(queue.shard);
    NETWORK.wait(context, caller, queue.generation, index, after, deadline)
}

pub(crate) fn e1000e_notify(
    context: &mut ThreadContext,
    handle: u64,
    receive: u64,
    transmit: u64,
) -> Result<u64, u32> {
    let needs = |tail, right| {
        if tail == u64::MAX {
            Rights::NONE
        } else {
            right
        }
    };
    let wanted = needs(receive, Rights::READ).union(needs(transmit, Rights::WRITE));
    let (caller, queue) = held(context, handle, Nic::E1000e, wanted)?;
    e1000e::notify(caller, queue.generation, receive, transmit)
}

pub(crate) fn e1000e_wait(
    context: &mut ThreadContext,
    handle: u64,
    after: u64,
    deadline: u64,
) -> Result<u64, u32> {
    let (caller, queue) = held(context, handle, Nic::E1000e, Rights::READ)?;
    e1000e::wait(context, caller, queue.generation, after, deadline)
}

pub(crate) fn e1000e_exchange(
    context: &mut ThreadContext,
    handle: u64,
    receive: u64,
    transmit: u64,
    timeout_ns: u64,
) -> Result<u64, u32> {
    let wanted = Rights::READ.union(Rights::WRITE);
    let (caller, queue) = held(context, handle, Nic::E1000e, wanted)?;
    e1000e::exchange(
        context,
        caller,
        queue.generation,
        receive,
        transmit,
        timeout_ns,
    )
}
