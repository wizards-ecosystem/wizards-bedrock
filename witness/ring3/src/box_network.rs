use core::sync::atomic::{AtomicU64, Ordering};

use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::{Call, PAGE_BYTES, Rights, witness};
use virtio::net::{Direction, Error, MAX_FRAME, PAGES, PAIRS, Queue};
use witness_rt::{Data, Entry, Ring};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::mailbox::{self, FRAME, MAIL_BYTES, Patience};
use crate::packet::{offer_packet, read_packet};
use crate::queue_pages::QueuePages;
use crate::worlds::{CHILD_FRAMES, create_world};
use crate::{MILLISECOND, NETWORK, call, uptime};

const QUEUE: u64 = 0x4000_0000;
const STACK_BASE: u64 = 0x4010_0000;
const RUNNING: u64 = u64::MAX;

// What the entry thread leaves for the thread the kernel pins to the queue's processor.
struct Handover {
    ring: AtomicU64,
    buffer: AtomicU64,
    channel: AtomicU64,
    generation: AtomicU64,
    addresses: [[AtomicU64; 2]; PAIRS],
    ended: AtomicU64,
}

static HANDOVER: Handover = Handover {
    ring: AtomicU64::new(0),
    buffer: AtomicU64::new(0),
    channel: AtomicU64::new(0),
    generation: AtomicU64::new(0),
    addresses: [const { [const { AtomicU64::new(0) }; 2] }; PAIRS],
    ended: AtomicU64::new(RUNNING),
};

// The channel that carries frames to and from the network, one per message.
pub(super) fn connect(program: &mut BootProgram) -> Result<u64, Failure> {
    let memory = program
        .session
        .submit(Submission {
            second: 1,
            flags: flags::NETWORK_QUEUE,
            ..Submission::simple(Opcode::MemoryCreate, 0, PAGES as u64)
        })?
        .value;
    let world = create_world(program, CHILD_FRAMES, 2)?;
    let attached = program.session.submit(Submission {
        second: memory,
        ..Submission::about(Opcode::VirtioNetworkAttach, 0, world, 0)
    })?;
    let (process, channel) = program.spawn_connected(Child {
        world,
        argument: NETWORK,
        stack_pages: STACK_PAGES,
        grants: None,
    })?;
    program.handle(Opcode::Close, process)?;
    let rights = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
    offer_packet(
        program,
        channel,
        &attached.value.to_le_bytes(),
        [(memory, rights)],
    )?;
    Ok(channel)
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (generation, [memory]) = read_packet(&mut session, &mut data, channel)?;
    let generation = u64::from_le_bytes(generation);
    session.map(0, memory, QUEUE, PAGES as u32, flags::MAP_WRITE)?;
    let requests: [Submission; PAIRS] = core::array::from_fn(|pair| Submission {
        offset: pair as u64,
        ..Submission::simple(Opcode::VirtioNetworkQueue, 0, generation)
    });
    for (slots, answer) in HANDOVER
        .addresses
        .iter()
        .zip(session.submit_batch(requests)?)
    {
        slots[0].store(answer.value, Ordering::Relaxed);
        slots[1].store(answer.extra, Ordering::Relaxed);
    }
    let stack = session.memory(STACK_PAGES)?;
    session.map(0, stack, STACK_BASE, STACK_PAGES, flags::MAP_WRITE)?;
    session.simple(Opcode::Close, stack)?;
    HANDOVER.buffer.store(entry.buffer(), Ordering::Relaxed);
    HANDOVER.channel.store(channel, Ordering::Relaxed);
    HANDOVER.generation.store(generation, Ordering::Relaxed);
    session.submit(Submission {
        handle: generation,
        offset: STACK_BASE + u64::from(STACK_PAGES) * PAGE_BYTES as u64,
        flags: flags::NETWORK_SHARD,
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

pub(super) fn thread() -> u64 {
    let ended = match crate::event::until(u64::MAX, || HANDOVER.ring.load(Ordering::Acquire) != 0)
        .and_then(|()| serve())
    {
        Err(Failure::Refused(_, status::PEER_CLOSED)) => witness::AGREED,
        Err(failure) => failure.exit_status(),
        Ok(never) => match never {},
    };
    HANDOVER.ended.store(ended, Ordering::Release);
    crate::event::signal();
    ended
}

fn serve() -> Result<core::convert::Infallible, Failure> {
    let mut session = Session::over(Ring::mapped(HANDOVER.ring.load(Ordering::Acquire)));
    let mut data = Data::mapped(HANDOVER.buffer.load(Ordering::Relaxed));
    let channel = HANDOVER.channel.load(Ordering::Relaxed);
    let generation = HANDOVER.generation.load(Ordering::Relaxed);
    let addresses = core::array::from_fn(|pair| {
        let [outbound, inbound]: &[AtomicU64; 2] = &HANDOVER.addresses[pair];
        [
            outbound.load(Ordering::Relaxed),
            inbound.load(Ordering::Relaxed),
        ]
    });
    let mut incoming = Queue::new(Direction::Receive, addresses);
    let mut outgoing = Queue::new(Direction::Transmit, addresses);
    let mut pages = QueuePages(QUEUE);
    let mut mail = [0; MAIL_BYTES];
    let mut frame = [0; MAX_FRAME];
    let notify = |direction: Direction| {
        let queue = direction as u64;
        call(
            Call::NetworkNotify,
            Opcode::VirtioNetworkQueue,
            [generation, queue, 0, 0, 0],
        )
    };
    let mut transmitting = false;
    incoming.receive(&mut pages, 1).map_err(broken)?;
    let mut sequence = notify(Direction::Receive)?;
    loop {
        let mut idle = true;
        if let Some(received) = incoming.poll(&pages).map_err(broken)? {
            for &packet in received.packets() {
                let frame = incoming
                    .read_frame(&pages, packet, &mut frame)
                    .map_err(broken)?;
                // A full channel loses the frame, as a full switch port does.
                mailbox::send(&mut session, &mut data, channel, FRAME, frame)?;
            }
            incoming.receive(&mut pages, 1).map_err(broken)?;
            sequence = notify(Direction::Receive)?;
            idle = false;
        }
        transmitting = transmitting && outgoing.poll(&pages).map_err(broken)?.is_none();
        if !transmitting
            && let Some((FRAME, frame)) =
                mailbox::receive(&mut session, &mut data, channel, Patience::Poll, &mut mail)?
        {
            outgoing.transmit(&mut pages, &[frame]).map_err(broken)?;
            notify(Direction::Transmit)?;
            transmitting = true;
            idle = false;
        }
        if idle {
            let deadline = uptime().saturating_add(MILLISECOND);
            let queue = Direction::Receive as u64;
            match call(
                Call::NetworkWait,
                Opcode::VirtioNetworkQueue,
                [generation, queue, sequence, deadline, 0],
            ) {
                Ok(next) => sequence = next,
                Err(Failure::Refused(_, status::TIMED_OUT)) => {}
                Err(failure) => return Err(failure),
            }
        }
    }
}

fn broken(_: Error) -> Failure {
    Failure::Child
}
