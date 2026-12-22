mod e1000e;
mod virtio;

use core::convert::Infallible;
use core::sync::atomic::{AtomicU64, Ordering};

use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::{PAGE_BYTES, Rights, witness};
use witness_rt::{Data, Entry, Ring};

use self::e1000e::E1000e;
use self::virtio::Virtio;
use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::mailbox::{self, FRAME, MAIL_BYTES, Patience};
use crate::packet::{offer_packet, read_packet};
use crate::queue_pages::{Loan, open_pair, send_pair};
use crate::worlds::{CHILD_FRAMES, create_world};
use crate::{MILLISECOND, uptime};

const QUEUE: u64 = 0x4000_0000;
const STACK_BASE: u64 = 0x4010_0000;
const RUNNING: u64 = u64::MAX;
const MOST_PAIRS: usize = if Virtio::PAIRS > E1000e::PAIRS {
    Virtio::PAIRS
} else {
    E1000e::PAIRS
};

trait Nic: Sized {
    const ROLE: u64;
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
    fn transmit(&mut self, frame: &[u8]) -> Result<(), Failure>;
    fn transmitted(&mut self) -> Result<bool, Failure>;
    fn wait(&mut self, deadline: u64) -> Result<(), Failure>;
}

// What the entry thread leaves for the thread the kernel pins to the queue's processor.
struct Handover {
    ring: AtomicU64,
    buffer: AtomicU64,
    channel: AtomicU64,
    queue: AtomicU64,
    addresses: [[AtomicU64; 2]; MOST_PAIRS],
    ended: AtomicU64,
}

static HANDOVER: Handover = Handover {
    ring: AtomicU64::new(0),
    buffer: AtomicU64::new(0),
    channel: AtomicU64::new(0),
    queue: AtomicU64::new(0),
    addresses: [const { [const { AtomicU64::new(0) }; 2] }; MOST_PAIRS],
    ended: AtomicU64::new(RUNNING),
};

// The channel that carries frames to and from the network, one per message, if there is a NIC.
pub(super) fn connect(program: &mut BootProgram) -> Result<Option<u64>, Failure> {
    match start::<Virtio>(program)? {
        None => start::<E1000e>(program),
        channel => Ok(channel),
    }
}

fn start<N: Nic>(program: &mut BootProgram) -> Result<Option<u64>, Failure> {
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
    let world = create_world(program, CHILD_FRAMES, 2)?;
    let attached = program.session.submit(Submission {
        second: memory,
        ..Submission::about(N::ATTACH, 0, world, 0)
    })?;
    let (process, channel) = program.spawn_connected(Child {
        world,
        argument: N::ROLE,
        stack_pages: STACK_PAGES,
        grants: None,
    })?;
    program.handle(Opcode::Close, process)?;
    let rights = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
    offer_packet(program, channel, &[], [(memory, rights)])?;
    let loan = Loan {
        world,
        card: N::SHARD,
        generation: attached.value,
    };
    let queue = open_pair(program, loan, 0)?;
    send_pair(program, channel, queue)?;
    Ok(Some(channel))
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    match entry.argument() {
        Virtio::ROLE => hand_over::<Virtio>(entry),
        E1000e::ROLE => hand_over::<E1000e>(entry),
        _ => Err(Failure::Entry),
    }
}

fn hand_over<N: Nic>(entry: &Entry) -> Result<u64, Failure> {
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
        second: N::ROLE,
        flags: N::SHARD,
        ..Submission::simple(Opcode::ThreadCreate, 0, crate::thread_entry())
    })?;
    // The last store, since the other thread takes the ring over as soon as it sees it.
    HANDOVER.ring.store(entry.ring(), Ordering::Release);
    crate::event::signal();
    crate::event::until(u64::MAX, || {
        HANDOVER.ended.load(Ordering::Acquire) != RUNNING
    })?;
    Ok(HANDOVER.ended.load(Ordering::Acquire))
}

pub(super) fn thread(role: u64) -> u64 {
    let ended = match crate::event::until(u64::MAX, || HANDOVER.ring.load(Ordering::Acquire) != 0)
        .and_then(|()| match role {
            Virtio::ROLE => serve::<Virtio>(),
            E1000e::ROLE => serve::<E1000e>(),
            _ => Err(Failure::Entry),
        }) {
        Err(Failure::Refused(_, status::PEER_CLOSED)) => witness::AGREED,
        Err(failure) => failure.exit_status(),
        Ok(never) => match never {},
    };
    HANDOVER.ended.store(ended, Ordering::Release);
    crate::event::signal();
    ended
}

fn serve<N: Nic>() -> Result<Infallible, Failure> {
    let mut session = Session::over(Ring::mapped(HANDOVER.ring.load(Ordering::Acquire)));
    let mut data = Data::mapped(HANDOVER.buffer.load(Ordering::Relaxed));
    let channel = HANDOVER.channel.load(Ordering::Relaxed);
    let mut nic = N::open(HANDOVER.queue.load(Ordering::Relaxed), |pair| {
        let [outbound, inbound]: &[AtomicU64; 2] = &HANDOVER.addresses[pair];
        [
            outbound.load(Ordering::Relaxed),
            inbound.load(Ordering::Relaxed),
        ]
    })?;
    let mut mail = [0; MAIL_BYTES];
    let mut transmitting = false;
    loop {
        // A full channel loses the frame, as a full switch port does.
        let received = nic.receive(|frame| {
            mailbox::send(&mut session, &mut data, channel, FRAME, frame).map(|_| ())
        })?;
        transmitting = transmitting && !nic.transmitted()?;
        if !transmitting
            && let Some((FRAME, frame)) =
                mailbox::receive(&mut session, &mut data, channel, Patience::Poll, &mut mail)?
        {
            nic.transmit(frame)?;
            transmitting = true;
        } else if !received {
            match nic.wait(uptime().saturating_add(MILLISECOND)) {
                Ok(()) | Err(Failure::Refused(_, status::TIMED_OUT)) => {}
                Err(failure) => return Err(failure),
            }
        }
    }
}
