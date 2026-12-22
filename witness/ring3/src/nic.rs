mod e1000e;
mod virtio;

use core::sync::atomic::{AtomicU64, Ordering};

use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::{PAGE_BYTES, Rights, witness};
use witness_rt::{Data, Entry};

pub(super) use self::e1000e::E1000e;
pub(super) use self::virtio::Virtio;
use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::packet::{offer_packet, read_packet};
use crate::queue_pages::{Loan, open_pair, send_pair};
use crate::worlds::{CHILD_FRAMES, CHILD_HANDLES, create_world_holding, retire_world};

const QUEUE: u64 = 0x4000_0000;
const STACK_BASE: u64 = 0x4010_0000;
const MOST_PAIRS: usize = if Virtio::PAIRS > E1000e::PAIRS {
    Virtio::PAIRS
} else {
    E1000e::PAIRS
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Awaited {
    Arrival,
    ArrivalOrRoom,
}

pub(super) trait Nic: Sized {
    const MEMORY: u64;
    const PAGES: usize;
    const PAIRS: usize;
    const ATTACH: Opcode;
    const ADDRESSES: Opcode;
    const SHARD: u64;

    fn open(queue: u64, pair: impl Fn(usize) -> [u64; 2]) -> Result<Self, Failure>;
    // Delivers the frames that have arrived; answers whether there were any.
    fn receive(
        &mut self,
        deliver: impl FnMut(&[u8]) -> Result<(), Failure>,
    ) -> Result<bool, Failure>;
    // How many frames `transmit` takes now.
    fn room(&mut self) -> Result<usize, Failure>;
    // The card sees the frames at the next `flush`.
    fn transmit(&mut self, frame: &[u8]) -> Result<(), Failure>;
    fn flush(&mut self) -> Result<(), Failure>;
    // Asks for an interrupt; answers whether what it would tell of has already happened.
    fn arm(&mut self, awaited: Awaited) -> Result<bool, Failure>;
}

// What the entry thread leaves for the thread the kernel pins to the queue's processor.
struct Handover {
    ring: AtomicU64,
    buffer: AtomicU64,
    channel: AtomicU64,
    queue: AtomicU64,
    addresses: [[AtomicU64; 2]; MOST_PAIRS],
}

static HANDOVER: Handover = Handover {
    ring: AtomicU64::new(0),
    buffer: AtomicU64::new(0),
    channel: AtomicU64::new(0),
    queue: AtomicU64::new(0),
    addresses: [const { [const { AtomicU64::new(0) }; 2] }; MOST_PAIRS],
};

// The world, code quota, process and channel of a driver that owns the card's first pair, if there
// is a card.
pub(super) fn start<N: Nic>(
    program: &mut BootProgram,
    role: u64,
    code_pages: u32,
) -> Result<Option<(u64, u64, u64, u64)>, Failure> {
    let memory = program.session.submit(Submission {
        second: 1,
        flags: N::MEMORY,
        ..Submission::simple(Opcode::MemoryCreate, 0, N::PAGES as u64)
    });
    let memory = match memory {
        Ok(memory) => memory.value,
        Err(Failure::Refused(_, status::UNAVAILABLE)) => return Ok(None),
        Err(failure) => return Err(failure),
    };
    let (world, quota) = create_world_holding(program, CHILD_FRAMES, 2, CHILD_HANDLES, code_pages)?;
    match launch::<N>(program, world, memory, role) {
        Ok((process, channel)) => Ok(Some((world, quota, process, channel))),
        Err(failure) => {
            let _ = retire_world(program, world);
            Err(failure)
        }
    }
}

fn launch<N: Nic>(
    program: &mut BootProgram,
    world: u64,
    memory: u64,
    role: u64,
) -> Result<(u64, u64), Failure> {
    let attached = program.session.submit(Submission {
        second: memory,
        ..Submission::about(N::ATTACH, 0, world, 0)
    })?;
    let (process, channel) = program.spawn_connected(Child {
        world,
        argument: role,
        stack_pages: STACK_PAGES,
        grants: None,
    })?;
    let rights = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
    offer_packet(program, channel, &[], [(memory, rights)])?;
    let loan = Loan {
        world,
        card: N::SHARD,
        generation: attached.value,
    };
    let queue = open_pair(program, loan, 0)?;
    send_pair(program, channel, queue)?;
    Ok((process, channel))
}

// The entry thread's whole part. The pinned thread then has the ring to itself and ends the process.
pub(super) fn hand_over<N: Nic>(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let ([], [memory]) = read_packet(&mut session, &mut data, channel)?;
    let ([], [queue]) = read_packet(&mut session, &mut data, channel)?;
    session.map(0, memory, QUEUE, N::PAGES as u32, flags::MAP_WRITE)?;
    for (pair, slots) in HANDOVER.addresses[..N::PAIRS].iter().enumerate() {
        let answer =
            session.submit(Submission::about(N::ADDRESSES, 0, queue, 0).offset(pair as u64))?;
        slots[0].store(answer.value, Ordering::Relaxed);
        slots[1].store(answer.extra, Ordering::Relaxed);
    }
    let stack = session.memory(STACK_PAGES)?;
    session.map(0, stack, STACK_BASE, STACK_PAGES, flags::MAP_WRITE)?;
    session.simple(Opcode::Close, stack)?;
    HANDOVER.buffer.store(entry.buffer(), Ordering::Relaxed);
    HANDOVER.channel.store(channel, Ordering::Relaxed);
    HANDOVER.queue.store(queue, Ordering::Relaxed);
    session.submit(Submission {
        handle: queue,
        offset: STACK_BASE + u64::from(STACK_PAGES) * PAGE_BYTES as u64,
        second: entry.argument(),
        flags: N::SHARD,
        ..Submission::simple(Opcode::ThreadCreate, 0, crate::thread_entry())
    })?;
    // The last store, since the other thread takes the ring over as soon as it sees it.
    HANDOVER.ring.store(entry.ring(), Ordering::Release);
    crate::event::signal();
    witness_rt::exit_thread(witness::AGREED)
}

pub(super) struct Lent<N> {
    pub(super) ring: u64,
    pub(super) data: Data,
    pub(super) channel: u64,
    pub(super) queue: u64,
    pub(super) nic: N,
}

// Called once, by the pinned thread.
pub(super) fn take<N: Nic>() -> Result<Lent<N>, Failure> {
    crate::event::until(u64::MAX, || HANDOVER.ring.load(Ordering::Acquire) != 0)?;
    let queue = HANDOVER.queue.load(Ordering::Relaxed);
    let nic = N::open(queue, |pair| {
        let [outbound, inbound]: &[AtomicU64; 2] = &HANDOVER.addresses[pair];
        [
            outbound.load(Ordering::Relaxed),
            inbound.load(Ordering::Relaxed),
        ]
    })?;
    Ok(Lent {
        ring: HANDOVER.ring.load(Ordering::Relaxed),
        data: Data::mapped(HANDOVER.buffer.load(Ordering::Relaxed)),
        channel: HANDOVER.channel.load(Ordering::Relaxed),
        queue,
        nic,
    })
}
