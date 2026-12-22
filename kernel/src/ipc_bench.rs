use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};

use world_tree::{Limits, NodeRef};
use wost::arch::current::{cpu::CounterAccess, percpu};
use wost::mm::pool;
use wost::sync::{Leaf, SpinLock};

use crate::arena::Local;
use crate::channel::{self, Endpoint, NONE_MOVED, NONE_RECEIVED, Peer, WriteRefusal};
use crate::processors::MAX_PROCESSORS;
use crate::thread::{self, ThreadContext};
use crate::world::{self, Request, Time, registry};
use crate::{info, time, warn};

const MESSAGES: u32 = 32_768;
const NS_PER_SECOND: u64 = 1000 * time::NANOSECONDS_PER_MS;
const TIMEOUT_NS: u64 = 30 * NS_PER_SECOND;
const WAITING: u8 = 0;
const READY: u8 = 1;
const DONE: u8 = 2;
const FAILED: u8 = 3;

struct Sender {
    endpoint: SpinLock<Leaf, Option<Peer>>,
    state: AtomicU8,
    processors: AtomicU64,
}

impl Sender {
    const fn new() -> Self {
        Self {
            endpoint: SpinLock::new(None),
            state: AtomicU8::new(DONE),
            processors: AtomicU64::new(0),
        }
    }
}

static SENDERS: [Sender; MAX_PROCESSORS] = [const { Sender::new() }; MAX_PROCESSORS];
static START: AtomicBool = AtomicBool::new(false);
static STOP: AtomicBool = AtomicBool::new(false);

struct Lane {
    source: Peer,
    receiver: Local<Endpoint>,
    next: u32,
}

pub(crate) fn run(context: &mut ThreadContext) {
    #[cfg(not(any(feature = "ipc-counted-pins", feature = "ipc-quiescent-pins")))]
    info!("ipc-bench: per-cpu image marker v1");
    #[cfg(feature = "ipc-quiescent-pins")]
    info!("ipc-bench: quiescent image marker v1");
    #[cfg(all(feature = "ipc-counted-pins", not(feature = "ipc-quiescent-pins")))]
    info!("ipc-bench: image marker v1");
    let Some(root) = world::root().filter(|_| time::is_calibrated()) else {
        warn!("ipc-bench: needs a root world and a calibrated clock");
        return;
    };
    let online = percpu::online_count();
    let maximum = online.saturating_sub(1).max(1);
    for count in [1, 2, 4, 8, MAX_PROCESSORS].map(|count| count.min(maximum)) {
        let mut worlds = Vec::new();
        let result = measure(context, root, count, &mut worlds);
        let reclaim_start = time::scheduler_now_ns();
        for &node in &worlds {
            world::kill(node);
        }
        if !wait_for(context, || {
            crate::reaper::is_idle() && worlds.iter().all(|&node| registry::state(node).is_none())
        }) {
            warn!("ipc-bench: world teardown timed out");
            return;
        }
        let reclaim = time::scheduler_now_ns().saturating_sub(reclaim_start);
        match result {
            Ok((elapsed, processors)) => {
                let messages = count as u64 * u64::from(MESSAGES);
                let rate = messages * NS_PER_SECOND / elapsed;
                info!(
                    "ipc-bench: online={online} senders={count} sender_cpus={processors:#x} messages={messages} elapsed_ns={elapsed} messages_per_second={rate} reclaim_ns={reclaim}"
                );
            }
            Err(reason) => {
                warn!("ipc-bench: {count} sender(s): {reason}");
                return;
            }
        }
        if count == maximum {
            break;
        }
    }
}

fn child(
    context: &mut ThreadContext,
    root: NodeRef,
    worlds: &mut Vec<NodeRef>,
) -> Result<NodeRef, &'static str> {
    let request = Request {
        per_colour: 64,
        mask: 0,
        limits: Limits {
            descendants: 0,
            threads: 0,
            handles: 0,
        },
        time: Time {
            precision_ns: 0,
            counter: CounterAccess::Trapped,
            recording: None,
        },
        code_pages: 0,
    };
    let node = world::create(context, root, request).map_err(|_| "could not reserve a world")?;
    worlds.push(node);
    Ok(node)
}

fn measure(
    context: &mut ThreadContext,
    root: NodeRef,
    count: usize,
    worlds: &mut Vec<NodeRef>,
) -> Result<(u64, u64), &'static str> {
    let sink = child(context, root, worlds)?;
    let receiver = registry::hold(sink).ok_or("receiver world disappeared")?;
    let mut lanes = Vec::with_capacity(count);
    for _ in 0..count {
        let node = child(context, root, worlds)?;
        let source = registry::hold(node).ok_or("sender world disappeared")?;
        let frames = Endpoint::frames_for(2).ok_or("could not size a channel")?;
        let mut earmark = pool::earmark(context, source.arena(), frames)
            .map_err(|_| "could not reserve a channel")?;
        let (send, receive) =
            channel::create(&mut earmark, &source).ok_or("could not create a channel")?;
        drop(earmark);
        let frames = Endpoint::frames_for(1).ok_or("could not size a receiver")?;
        let mut earmark = pool::earmark(context, receiver.arena(), frames)
            .map_err(|_| "could not reserve a receiver")?;
        let receive = channel::rehome(
            &mut earmark,
            &receiver,
            Peer {
                world: node,
                endpoint: receive,
            },
        )
        .ok_or("could not move the receiver to the shared world")?;
        lanes.push(Lane {
            source: Peer {
                world: node,
                endpoint: send,
            },
            receiver: receive,
            next: 0,
        });
    }

    START.store(false, Ordering::Release);
    STOP.store(false, Ordering::Release);
    let mut started = 0;
    for (index, lane) in lanes.iter().enumerate() {
        let sender = &SENDERS[index];
        *sender.endpoint.lock_leaf() = Some(lane.source);
        sender.processors.store(0, Ordering::Relaxed);
        sender.state.store(WAITING, Ordering::Release);
        if thread::spawn(context, "ipc-bench-sender", send, index).is_err() {
            sender.endpoint.lock_leaf().take();
            sender.state.store(FAILED, Ordering::Release);
            break;
        }
        started += 1;
        if !wait_for(context, || sender.state.load(Ordering::Acquire) != WAITING)
            || sender.state.load(Ordering::Acquire) != READY
        {
            break;
        }
    }
    let senders = &SENDERS[..started];
    let elapsed = if started == count
        && senders
            .iter()
            .all(|sender| sender.state.load(Ordering::Acquire) == READY)
    {
        let start = time::scheduler_now_ns();
        START.store(true, Ordering::Release);
        collect(context, &receiver, &mut lanes, start)
    } else {
        Err("could not start all senders")
    };
    STOP.store(true, Ordering::Release);
    START.store(true, Ordering::Release);
    if !wait_for(context, || {
        senders
            .iter()
            .all(|sender| sender.state.load(Ordering::Acquire) >= DONE)
    }) {
        return Err("sender cleanup timed out");
    }
    let processors = senders.iter().fold(0, |mask, sender| {
        mask | sender.processors.load(Ordering::Acquire)
    });
    elapsed.map(|elapsed| (elapsed, processors))
}

fn wait_for(context: &mut ThreadContext, mut ready: impl FnMut() -> bool) -> bool {
    let deadline = time::scheduler_now_ns().saturating_add(TIMEOUT_NS);
    while !ready() {
        if time::scheduler_now_ns() >= deadline {
            return false;
        }
        thread::yield_now(context);
    }
    true
}

fn send(context: &mut ThreadContext, index: usize) {
    let sender = &SENDERS[index];
    let endpoint = sender.endpoint.lock_leaf().take();
    let Some((endpoint, world)) =
        endpoint.and_then(|peer| registry::hold(peer.world).map(|world| (peer.endpoint, world)))
    else {
        sender.state.store(FAILED, Ordering::Release);
        return;
    };
    sender.state.store(READY, Ordering::Release);
    while !START.load(Ordering::Acquire) {
        thread::yield_now(context);
    }
    let mut moved = NONE_MOVED;
    let mut sequence = 0;
    let mut mask = 0;
    while sequence < MESSAGES && !STOP.load(Ordering::Acquire) {
        let cpu = percpu::processor();
        match channel::write(
            &world,
            endpoint,
            &sequence.to_le_bytes(),
            &mut moved,
            0,
            None,
        ) {
            Ok(_) => {
                mask |= 1 << cpu;
                sequence += 1;
            }
            Err(WriteRefusal::Full) => thread::yield_now(context),
            Err(_) => break,
        }
    }
    drop(world);
    sender.processors.store(mask, Ordering::Relaxed);
    sender.state.store(
        if sequence == MESSAGES { DONE } else { FAILED },
        Ordering::Release,
    );
}

fn collect(
    context: &mut ThreadContext,
    world: &world::World,
    lanes: &mut [Lane],
    start: u64,
) -> Result<u64, &'static str> {
    let mut payload = [0; 4];
    let mut received = NONE_RECEIVED;
    let mut left = lanes.len() * MESSAGES as usize;
    while left != 0 {
        let mut advanced = false;
        for lane in lanes.iter_mut().filter(|lane| lane.next < MESSAGES) {
            if let Some((bytes, handles, caller)) = channel::take(
                world,
                lane.receiver,
                (4, 0, 0, false),
                &mut payload,
                &mut received,
            ) {
                if bytes != 4
                    || handles != 0
                    || caller.is_some()
                    || u32::from_le_bytes(payload) != lane.next
                {
                    return Err("unexpected channel message");
                }
                lane.next += 1;
                left -= 1;
                advanced = true;
            }
        }
        let elapsed = time::scheduler_now_ns().saturating_sub(start);
        if !time::is_calibrated() || elapsed >= TIMEOUT_NS {
            return Err("the clock was revoked or message delivery timed out");
        }
        if SENDERS[..lanes.len()]
            .iter()
            .any(|sender| sender.state.load(Ordering::Acquire) == FAILED)
        {
            return Err("a channel write was refused");
        }
        if left == 0 {
            return Ok(elapsed.max(1));
        }
        if !advanced {
            thread::yield_now(context);
        }
    }
    Err("no messages were measured")
}
