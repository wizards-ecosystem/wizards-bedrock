use core::net::{Ipv4Addr, SocketAddrV4};
use core::sync::atomic::{AtomicUsize, Ordering};
use core::time::Duration;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{Context, Error, Result, anyhow, bail, ensure};
use boot_record::{Exit, Fault, Record};
use native_abi::witness::echoed::{
    BAIT, BREACH_PORT, Breach, Count, ECHO_PORT, FLOOD, FLOOD_PORT, MARKER, Report, SEARCHED,
    SESSION_BASE, STOP, TERM,
};
use native_abi::witness::{LOADER_AGREED, SUPERVISOR_AGREED};
use net_core::stack::{BACKLOG, RECEIVE_BYTES};
use socket_abi::{AREAS, TEXT_BYTES};

use super::{
    BlockFixture, Control, Event, Installation, Machine, Nic, Processors, Remapping, serial,
};
use crate::cargo::Profile;
use crate::image::{self, Kernel};
use crate::paths::{NETWORK_BINARY, Paths, RunDirectory};

const TENANTS: [Ipv4Addr; 2] = [Ipv4Addr::new(10, 0, 2, 65), Ipv4Addr::new(10, 0, 2, 66)];
const HOSTILE: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 67);
const CLOSED_PORT: u16 = 9;
// The first filter passes ports 7 to 9 and the second port 7 alone. Behind a filter a port is silent.
const FILTERED_PORTS: [u16; 2] = [10, CLOSED_PORT];

// For one machine, from its launch to its last connection.
const DEADLINE: Duration = Duration::from_secs(300);
// A connection that meets the deadline has this long to say which one it was.
const GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);
// Running time after the last connection, so a panic it caused shows.
const SETTLE: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_millis(200);
const TAKING: Duration = Duration::from_millis(1);
// QEMU ends a connection that the guest leaves unanswered after 75 seconds, which is no refusal.
const REFUSAL: Duration = Duration::from_secs(30);
// Long enough for the answer of a guest that gives one.
const SILENCE: Duration = Duration::from_secs(3);
// The state of a listener in Linux's list of sockets.
const LISTENING: &str = "0A";

const SEGMENT_BYTES: usize = 1460;
// More than the guest and QEMU hold for one connection.
const LONG_BYTES: usize = (1 << 20) + 1;
const SIZES: [usize; 10] = [
    1,
    SEGMENT_BYTES - 1,
    SEGMENT_BYTES,
    SEGMENT_BYTES + 1,
    TEXT_BYTES - 1,
    TEXT_BYTES,
    TEXT_BYTES + 1,
    RECEIVE_BYTES,
    RECEIVE_BYTES + 1,
    LONG_BYTES,
];
// The way there and back holds it, so all of it can be sent before any is read. It is less than the
// 128 KiB QEMU buffers one way, because QEMU asserts when a reset finds that buffer full.
const UNREAD_BYTES: usize = 3 * RECEIVE_BYTES;
const WORKERS: usize = 4;
// Every whole stretch this long of what an echoing tenant is sent starts with the marker.
const MARKED_BYTES: usize = 1 << 10;

const PAGE_FAULT: u64 = 14;
// By a program that read where nothing is mapped.
const USER_READ: u64 = 4;
const CROWD: usize = AREAS + AREAS / 2;
// QEMU loses what it has sent on a connection when the guest answers its SYN twice.
const _: () = assert!(
    CROWD <= BACKLOG,
    "the guest cannot take every handshake of a crowd the first time"
);

// Connections that stay open while the listener moves, and those that come one after another.
const HELD: usize = 8;
const NEWCOMERS: usize = 48;
// The connection that waited for the service is one more.
const _: () = assert!(
    1 + HELD < TERM && TERM < 1 + HELD + NEWCOMERS,
    "the listener does not move while the newcomers connect"
);

// Shows that a flood does not starve another tenant, not how the two share. What one leaves idle the
// other may use, so a tight bound would fail a correct service.
const MOST_SLOWDOWN: u32 = 8;

type Scenario = fn(&[Tenant], Instant) -> Result<()>;
const SCENARIOS: [(&str, Scenario); 6] = [
    ("every size", every_size),
    ("half closes", half_closes),
    ("resets", resets),
    ("refusals", refusals),
    ("both echoing tenants at once", both_at_once),
    ("more connections than areas", crowds),
];

// The host's port for one of the guest's. The guest sees the client's port behind QEMU's one
// address, so a second host port would let two open connections look like one to it.
struct Forward {
    door: SocketAddrV4,
    turn: Mutex<()>,
}

impl Forward {
    // QEMU listens with a backlog of one, and the host drops or resets what comes past it. So each
    // connection waits until QEMU has taken the one before.
    fn connect(&self, deadline: Instant) -> Result<TcpStream> {
        let _turn = self
            .turn
            .lock()
            .map_err(|_| anyhow!("another connection's thread panicked"))?;
        let stream = TcpStream::connect_timeout(&self.door.into(), left(deadline))
            .map_err(|error| explain(error, "connecting to QEMU's forwarded port"))?;
        while self.untaken()? != 0 {
            ensure!(
                Instant::now() < deadline,
                "QEMU did not take a connection before the deadline"
            );
            std::thread::sleep(TAKING);
        }
        Ok(stream)
    }

    // Linux shows the length of a listener's queue as what it has received.
    fn untaken(&self) -> Result<u32> {
        let door = format!(
            "{:08X}:{:04X}",
            u32::from_ne_bytes(self.door.ip().octets()),
            self.door.port()
        );
        let sockets =
            std::fs::read_to_string("/proc/net/tcp").context("reading the host's connections")?;
        sockets
            .lines()
            .find_map(|line| {
                let fields: Vec<_> = line.split_whitespace().collect();
                match fields[..] {
                    [_, local, _, LISTENING, queues, ..] if local == door => {
                        let (_, received) = queues.split_once(':')?;
                        u32::from_str_radix(received, 16).ok()
                    }
                    _ => None,
                }
            })
            .with_context(|| format!("QEMU no longer listens on {}", self.door))
    }
}

// The guest's address and its forwarded ports.
#[derive(Clone)]
struct Tenant {
    guest: Ipv4Addr,
    echo: Arc<Forward>,
    // Without a listener, on the tenant whose filter passes such a port.
    closed: Option<Arc<Forward>>,
    filtered: Arc<Forward>,
}

// The two ports of the tenant that attacks the service, and how each of its programs breaks the
// protocol in the end.
struct Hostile {
    flood: Arc<Forward>,
    breach: Arc<Forward>,
    flooder: Breach,
    breaker: Breach,
}

// An end that the check waits for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum End {
    HandedOn,
    // A program read a session that the stack had ended.
    SessionGone,
    Contained,
    Stopped,
    Supervisor,
    Loader,
}

// What the supervisor counted until one program's end, by `Count`.
#[derive(Clone, Copy)]
struct Sample([u64; Count::ALL.len()]);

impl Sample {
    const fn of(self, count: Count) -> u64 {
        self.0[count as usize]
    }

    // What came after `earlier`.
    fn since(self, earlier: Self) -> Self {
        let mut counts = self.0;
        for (count, before) in counts.iter_mut().zip(earlier.0) {
            *count = count.saturating_sub(before);
        }
        Self(counts)
    }
}

// What the kernel's records tell the traffic: which programs ended, and the counts after each.
struct Guest {
    ends: Receiver<End>,
    samples: Receiver<Sample>,
    deadline: Instant,
}

impl Guest {
    // Waits for exactly these ends, in any order.
    fn expect(&self, ends: &[End]) -> Result<()> {
        let mut due = ends.to_vec();
        while !due.is_empty() {
            let end = self
                .ends
                .recv_timeout(left(self.deadline))
                .map_err(|_| anyhow!("no program ended as expected: {due:?}"))?;
            let place = due.iter().position(|it| *it == end);
            let place = place.with_context(|| format!("{end:?} came where {due:?} was due"))?;
            due.swap_remove(place);
        }
        Ok(())
    }

    // The counts that follow the end of one program.
    fn expect_program(&self, end: End) -> Result<Sample> {
        self.expect(&[end])?;
        let sample = self
            .samples
            .recv_timeout(left(self.deadline))
            .map_err(|_| anyhow!("no counts came after {end:?}"))?;
        let strays = sample.of(Count::Strays);
        ensure!(
            strays == 0,
            "{strays} frames reached a tenant with another's hardware address"
        );
        Ok(sample)
    }
}

pub(crate) fn check(paths: &Paths) -> Result<()> {
    ensure!(
        cfg!(target_os = "linux"),
        "the echo check paces its connections by what Linux shows of them"
    );
    let run = RunDirectory::create(paths)?;
    image::build_with_program(
        paths,
        Profile::Release,
        Kernel::Shipped,
        NETWORK_BINARY,
        &run.image(),
        None,
    )?;
    // Each program breaks the protocol in one way for each card, so two cards see all four.
    for (card, nic, flooder, breaker) in [
        ("VirtIO", Nic::Virtio, Breach::Index, Breach::Kind),
        ("82574L", Nic::E1000e, Breach::Length, Breach::Form),
    ] {
        exercise(&run, nic, flooder, breaker)
            .with_context(|| format!("echoing over the {card} card"))?;
        println!("[xtask] two tenants echoed every byte beside a hostile one over the {card} card");
    }
    Ok(())
}

fn exercise(run: &RunDirectory, nic: Nic, flooder: Breach, breaker: Breach) -> Result<()> {
    let mut backend = "user,id=wizardnet,ipv6=off,restrict=on".to_owned();
    for (guest, ports) in [
        (TENANTS[0], &[ECHO_PORT, CLOSED_PORT, FILTERED_PORTS[0]][..]),
        (TENANTS[1], &[ECHO_PORT, FILTERED_PORTS[1]]),
        (HOSTILE, &[FLOOD_PORT, BREACH_PORT]),
    ] {
        for port in ports {
            // QEMU binds a free host port for zero, so two checks at once cannot collide.
            backend.push_str(&format!(",hostfwd=tcp:127.0.0.1:0-{guest}:{port}"));
        }
    }
    let command = Installation::locate()?.command_with_nic(
        run,
        Remapping::Present,
        Processors::Four,
        BlockFixture::ReadOnly,
        &backend,
        nic,
    )?;
    let mut machine = Machine::launch(command, Control::Qmp)?;
    let deadline = Instant::now() + DEADLINE;
    let forwards = machine.qmp()?.human("info usernet")?;
    let mut tenants = Vec::new();
    for (guest, filtered) in TENANTS.into_iter().zip(FILTERED_PORTS) {
        let closed = (filtered != CLOSED_PORT).then_some(CLOSED_PORT);
        tenants.push(Tenant {
            guest,
            echo: forwarded(&forwards, guest, ECHO_PORT)?,
            closed: closed
                .map(|port| forwarded(&forwards, guest, port))
                .transpose()?,
            filtered: forwarded(&forwards, guest, filtered)?,
        });
    }
    let hostile = Hostile {
        flood: forwarded(&forwards, HOSTILE, FLOOD_PORT)?,
        breach: forwarded(&forwards, HOSTILE, BREACH_PORT)?,
        flooder,
        breaker,
    };
    let (ended, ends) = mpsc::channel();
    let (counted, samples) = mpsc::channel();
    let guest = Guest {
        ends,
        samples,
        deadline,
    };
    let records = Records {
        ended,
        counted,
        counts: [None; Count::ALL.len()],
    };
    let traffic = std::thread::spawn(move || converse(&tenants, &hostile, &guest));
    watch(&mut machine, traffic, records, deadline)
}

fn forwarded(forwards: &str, guest: Ipv4Addr, port: u16) -> Result<Arc<Forward>> {
    let (guest, port) = (guest.to_string(), port.to_string());
    let door = forwards
        .lines()
        .find_map(|line| {
            let fields: Vec<_> = line.split_whitespace().collect();
            match fields[..] {
                ["TCP[HOST_FORWARD]", _, host, host_port, to, to_port, ..]
                    if to == guest && to_port == port =>
                {
                    format!("{host}:{host_port}").parse().ok()
                }
                _ => None,
            }
        })
        .with_context(|| format!("QEMU lists no host port for {guest}:{port}: {forwards}"))?;
    Ok(Arc::new(Forward {
        door,
        turn: Mutex::new(()),
    }))
}

// Sorts what the kernel records of programs that end.
struct Records {
    ended: Sender<End>,
    counted: Sender<Sample>,
    counts: [Option<u64>; Count::ALL.len()],
}

impl Records {
    // Answers whether the traffic still listens, which it does until it ends.
    fn take(&mut self, record: Record) -> Result<bool> {
        let end = match record {
            Record::Exit(Exit { status }) => match (Report::decode(status), status) {
                (Some(Report::Count(count, value)), _) => return self.count(count, value),
                (Some(Report::HandedOn), _) => End::HandedOn,
                (Some(Report::Contained), _) => End::Contained,
                (Some(Report::Stopped), _) => End::Stopped,
                (Some(Report::Leaked), _) => {
                    bail!("a hostile program found bytes in its session that only others were sent")
                }
                (Some(Report::Blind), _) => {
                    bail!("a hostile program did not find in its session what it was sent itself")
                }
                (Some(Report::Admitted), _) => {
                    bail!("the stack took a claim or a port that it had to refuse")
                }
                (Some(Report::Outlived), _) => {
                    bail!("a program could still read its session after the stack had ended it")
                }
                (None, SUPERVISOR_AGREED) => End::Supervisor,
                (None, LOADER_AGREED) => End::Loader,
                (None, _) => bail!("a program ended with {status:#x}"),
            },
            Record::Fault(Fault {
                vector: PAGE_FAULT,
                error: USER_READ,
                address: SESSION_BASE,
                ..
            }) => End::SessionGone,
            Record::Fault(fault) => bail!("a program faulted: {fault:x?}"),
            _ => return Ok(true),
        };
        Ok(self.ended.send(end).is_ok())
    }

    fn count(&mut self, count: Count, value: u64) -> Result<bool> {
        let earlier = self.counts[count as usize].replace(value);
        ensure!(earlier.is_none(), "{count:?} was counted twice");
        if self.counts.iter().all(Option::is_some) {
            let sample = Sample(self.counts.map(Option::unwrap_or_default));
            self.counts = [None; Count::ALL.len()];
            return Ok(self.counted.send(sample).is_ok());
        }
        Ok(true)
    }
}

fn watch(
    machine: &mut Machine,
    traffic: JoinHandle<Result<()>>,
    mut records: Records,
    deadline: Instant,
) -> Result<()> {
    let mut until = deadline + GRACE;
    let mut traffic = Some(traffic);
    loop {
        if let Some(finished) = traffic.take_if(|traffic| traffic.is_finished()) {
            conclude(finished, machine)?;
            until = Instant::now() + SETTLE;
        }
        match machine.next(until.min(Instant::now() + POLL))? {
            Event::Line(line) => {
                serial::require_no_panic(&line, "network service")?;
                ensure!(!line.contains("iommu: fault"), "{line}");
                if let Some(record) = serial::read_record(&line)?
                    && !records.take(record)?
                {
                    // Its own failure says more than the program that ended after it.
                    if let Some(ending) = traffic.take() {
                        conclude(ending, machine)?;
                    }
                    bail!("a program ended after the last connection: {line}");
                }
            }
            Event::Exited(status) => bail!("QEMU exited while the tenants served ({status})"),
            Event::TimedOut if Instant::now() < until => {}
            Event::TimedOut if traffic.is_none() => return Ok(()),
            Event::TimedOut => {
                machine.report_hang();
                bail!(
                    "the connections did not finish within {} seconds",
                    DEADLINE.as_secs()
                );
            }
        }
    }
}

fn conclude(traffic: JoinHandle<Result<()>>, machine: &mut Machine) -> Result<()> {
    traffic
        .join()
        .map_err(|_| anyhow!("the traffic thread panicked"))?
        .inspect_err(|_| machine.report_hang())
}

fn converse(tenants: &[Tenant], hostile: &Hostile, guest: &Guest) -> Result<()> {
    let deadline = guest.deadline;
    for tenant in tenants {
        engage(&tenant.echo, &[1], deadline)
            .and_then(|peer| peer.expect(&[1]).and_then(|()| peer.finish()))
            .with_context(|| format!("waiting for {} to serve", tenant.guest))?;
    }
    let moved = timed("a listener that moves", || {
        hand_on(&tenants[0], deadline)?;
        guest.expect_program(End::HandedOn)
    })?;
    for (name, scenario) in SCENARIOS {
        timed(name, || scenario(tenants, deadline))?;
    }
    let attacked = timed("a hostile tenant", || {
        beside_hostile(tenants, hostile, guest)
    })?;
    let refused = attacked.since(moved);
    for (tenant, count) in tenants
        .iter()
        .zip([Count::RefusedToFirst, Count::RefusedToSecond])
    {
        ensure!(
            refused.of(count) != 0,
            "the filter of {} refused no frame",
            tenant.guest
        );
    }
    timed("counts", || count(tenants, guest))?;
    guest.expect(&[End::Supervisor, End::Loader])
}

fn timed<T>(name: &str, scenario: impl FnOnce() -> Result<T>) -> Result<T> {
    let started = Instant::now();
    let answer = scenario().with_context(|| format!("trying {name}"))?;
    println!(
        "[xtask] echo: {name} in {} ms",
        started.elapsed().as_millis()
    );
    Ok(answer)
}

// A connection that has answered. The guest does not tell when a listener opens, and refuses every
// connection until then.
fn engage(to: &Forward, sent: &[u8], deadline: Instant) -> Result<Peer> {
    while Instant::now() < deadline {
        let peer = Peer::connect(to, deadline)?;
        peer.stream.set_read_timeout(Some(left(deadline)))?;
        let waiting = (&peer.stream)
            .write_all(sent)
            .and_then(|()| peer.stream.peek(&mut [0]));
        if !is_ended(&waiting) {
            waiting.map_err(|error| explain(error, "waiting for the first byte"))?;
            return Ok(peer);
        }
        std::thread::sleep(RETRY);
    }
    bail!("the guest refused every connection")
}

// The first program's listener goes to the second while connections arrive without a pause. Those
// already open stay with the first, which ends with the last of them.
fn hand_on(tenant: &Tenant, deadline: Instant) -> Result<()> {
    let mut held = Vec::new();
    for _ in 0..HELD {
        let peer = Peer::connect(&tenant.echo, deadline)?;
        let body = peer.pattern(2 * TEXT_BYTES);
        peer.send(&body[..TEXT_BYTES])?;
        peer.expect(&body[..TEXT_BYTES])?;
        held.push((peer, body));
    }
    let arrived = on_threads((0..AREAS - HELD).map(|_| {
        let tenant = tenant.clone();
        move || {
            (0..NEWCOMERS / (AREAS - HELD)).try_for_each(|_| echo(&tenant, RECEIVE_BYTES, deadline))
        }
    }));
    for _ in HELD..AREAS {
        next_of(&arrived)?;
    }
    for (peer, body) in &held {
        peer.send(&body[TEXT_BYTES..])?;
        peer.expect(&body[TEXT_BYTES..])?;
        peer.finish()?;
    }
    Ok(())
}

// Whole bodies there and back on every worker's connection at once.
fn load(tenant: &Tenant, deadline: Instant) -> Result<Duration> {
    let started = Instant::now();
    let ended = on_threads((0..WORKERS).map(|_| {
        let tenant = tenant.clone();
        move || echo(&tenant, LONG_BYTES, deadline)
    }));
    for _ in 0..WORKERS {
        next_of(&ended)?;
    }
    Ok(started.elapsed())
}

// The bytes a hostile program waits for: its breach, and what it must find in its session.
fn orders(breach: Breach) -> Vec<u8> {
    [&[breach as u8], &BAIT[..]].concat()
}

fn beside_hostile(tenants: &[Tenant], hostile: &Hostile, guest: &Guest) -> Result<Sample> {
    let deadline = guest.deadline;
    let alone = load(&tenants[0], deadline)?;
    let flood = Arc::new(engage(&hostile.flood, &orders(hostile.flooder), deadline)?);
    let taken = Arc::new(AtomicUsize::new(0));
    let reader = {
        let (flood, taken) = (Arc::clone(&flood), Arc::clone(&taken));
        std::thread::spawn(move || drain(&flood, &taken))
    };
    // Their claims fill the endpoint that the flooder never reads again.
    let unread = (0..AREAS)
        .map(|_| Peer::connect(&hostile.flood, deadline))
        .collect::<Result<Vec<_>>>()?;

    let before = taken.load(Ordering::Relaxed);
    let beside = load(&tenants[0], deadline).context("beside the flood")?;
    let flooded = taken.load(Ordering::Relaxed) - before;
    println!(
        "[xtask] echo: {} bytes each way in {} ms alone and in {} ms beside {flooded} bytes of flood",
        WORKERS * LONG_BYTES,
        alone.as_millis(),
        beside.as_millis()
    );
    ensure!(
        flooded >= LONG_BYTES / 4,
        "the flood stood still, so it starved nobody"
    );
    ensure!(
        beside <= alone * MOST_SLOWDOWN,
        "the flood starved another tenant"
    );

    let (breach, sent) = (Arc::clone(&hostile.breach), orders(hostile.breaker));
    let breaker = std::thread::spawn(move || engage(&breach, &sent, deadline));
    while !breaker.is_finished() {
        for tenant in tenants {
            echo(tenant, RECEIVE_BYTES, deadline).context("beside forged claims")?;
        }
    }
    let breaker = breaker
        .join()
        .map_err(|_| anyhow!("the thread of the rule breaker panicked"))?
        .context("waiting for the rule breaker")?;
    breaker.expect(&[SEARCHED])?;
    breaker.stop_sending()?;
    breaker.expect_any_end()?;
    guest.expect_program(End::SessionGone)?;

    let before = taken.load(Ordering::Relaxed);
    while taken.load(Ordering::Relaxed) - before < LONG_BYTES / 4 {
        ensure!(
            Instant::now() < deadline && !reader.is_finished(),
            "the flood stopped when the other session of its tenant ended"
        );
        std::thread::sleep(POLL);
    }
    flood.stop_sending()?;
    reader
        .join()
        .map_err(|_| anyhow!("the thread that reads the flood panicked"))??;
    let sample = guest.expect_program(End::Contained)?;
    for peer in &unread {
        peer.expect_any_end().context("a claim nobody read")?;
    }
    Ok(sample)
}

// Reads the flood until its connection ends.
fn drain(flood: &Peer, taken: &AtomicUsize) -> Result<()> {
    let mut buffer = [0; 16 << 10];
    loop {
        let read = flood.read(&mut buffer);
        if is_ended(&read) {
            return Ok(());
        }
        let count = read.map_err(|error| explain(error, "reading the flood"))?;
        ensure!(
            buffer[..count].iter().all(|byte| *byte == FLOOD),
            "the flood carried a byte that its program did not send"
        );
        taken.fetch_add(count, Ordering::Relaxed);
    }
}

// Ends both echoing tenants. Between their ends only the first has traffic, all of it known here.
fn count(tenants: &[Tenant], guest: &Guest) -> Result<()> {
    let stopped = |tenant: &Tenant| {
        stop(tenant, guest.deadline)
            .and_then(|()| guest.expect_program(End::Stopped))
            .with_context(|| format!("stopping {}", tenant.guest))
    };
    let earlier = stopped(&tenants[1])?;
    load(&tenants[0], guest.deadline)?;
    let spent = stopped(&tenants[0])?.since(earlier);

    let bytes = (WORKERS * LONG_BYTES) as u64;
    let (sent, received) = (
        spent.of(Count::TextBytesFromPrograms),
        spent.of(Count::TextBytesToPrograms),
    );
    ensure!(
        sent == bytes && received == bytes + STOP.len() as u64,
        "the stack copied {received} bytes to the program and {sent} from it for {bytes} echoed"
    );
    let (frames_in, frames_out) = (spent.of(Count::FramesIn), spent.of(Count::FramesOut));
    let (bytes_in, bytes_out) = (
        spent.of(Count::FrameBytesIn),
        spent.of(Count::FrameBytesOut),
    );
    ensure!(
        bytes_in > bytes && bytes_out > bytes,
        "the frames of {bytes} echoed bytes held {bytes_in} in and {bytes_out} out"
    );
    let frames = frames_in + frames_out;
    let each = |count: u64| count as f64 / frames as f64;
    println!(
        "[xtask] echo: {bytes} bytes each way took {frames_in} frames of {bytes_in} bytes in and \
         {frames_out} of {bytes_out} bytes out"
    );
    for (world, calls) in [
        ("driver", Count::DriverCalls),
        ("stack", Count::StackCalls),
        ("echo program", Count::EchoCalls),
    ] {
        let calls = spent.of(calls);
        ensure!(calls != 0, "the {world} never entered the kernel");
        println!(
            "[xtask] echo: {calls} kernel entries of the {world}, {:.3} per frame",
            each(calls)
        );
    }
    let copies = frames + spent.of(Count::TextsFromPrograms) + spent.of(Count::TextsToPrograms);
    let copied = bytes_in + bytes_out + sent + received;
    println!(
        "[xtask] echo: {copies} copies of {copied} bytes by the stack, {:.3} copies and {:.0} bytes \
         per frame",
        each(copies),
        each(copied)
    );
    Ok(())
}

fn stop(tenant: &Tenant, deadline: Instant) -> Result<()> {
    let peer = Peer::connect(&tenant.echo, deadline)?;
    peer.send(&STOP)?;
    peer.expect_any_end()
}

fn every_size(tenants: &[Tenant], deadline: Instant) -> Result<()> {
    for tenant in tenants {
        for length in SIZES {
            echo(tenant, length, deadline)?;
        }
    }
    Ok(())
}

// Reads only once everything is sent and the sending side is closed.
fn half_closes(tenants: &[Tenant], deadline: Instant) -> Result<()> {
    for tenant in tenants {
        let peer = Peer::connect(&tenant.echo, deadline)?;
        let body = peer.pattern(UNREAD_BYTES);
        peer.send(&body)
            .and_then(|()| peer.stop_sending())
            .and_then(|()| peer.expect(&body))
            .and_then(|()| peer.expect_end())
            .with_context(|| format!("half closing to {}", tenant.guest))?;
    }
    Ok(())
}

// One more than a session's areas, so an area that a reset never frees is missed.
fn resets(tenants: &[Tenant], deadline: Instant) -> Result<()> {
    for tenant in tenants {
        for round in 0..=AREAS {
            let peer = Peer::connect(&tenant.echo, deadline)?;
            peer.send(&peer.pattern(UNREAD_BYTES))
                .and_then(|()| peer.wait_for_bytes())
                .with_context(|| format!("before reset {round} to {}", tenant.guest))?;
            // Closing a socket that holds unread bytes resets its connection.
            drop(peer);
            echo(tenant, TEXT_BYTES, deadline).with_context(|| format!("after reset {round}"))?;
        }
    }
    Ok(())
}

// QEMU accepts for the guest, so a refusal shows as an end before any byte. A filter gives no
// answer, so its port shows nothing at all.
fn refusals(tenants: &[Tenant], deadline: Instant) -> Result<()> {
    for tenant in tenants {
        if let Some(closed) = &tenant.closed {
            let peer = Peer::connect(closed, deadline.min(Instant::now() + REFUSAL))?;
            peer.expect_any_end()
                .with_context(|| format!("a port of {} without a listener", tenant.guest))?;
        }
        let peer = Peer::connect(&tenant.filtered, deadline.min(Instant::now() + SILENCE))?;
        let read = peer.read(&mut [0]);
        ensure!(
            read.as_ref().is_err_and(is_late),
            "a port behind the filter of {} answered with {read:?}",
            tenant.guest
        );
    }
    Ok(())
}

fn both_at_once(tenants: &[Tenant], deadline: Instant) -> Result<()> {
    let workers = (0..WORKERS).flat_map(|first| tenants.iter().map(move |tenant| (first, tenant)));
    let ended = on_threads(workers.map(|(first, tenant)| {
        let tenant = tenant.clone();
        move || {
            (0..SIZES.len())
                .try_for_each(|step| echo(&tenant, SIZES[(first + step) % SIZES.len()], deadline))
        }
    }));
    for _ in 0..WORKERS * tenants.len() {
        next_of(&ended)?;
    }
    Ok(())
}

fn crowds(tenants: &[Tenant], deadline: Instant) -> Result<()> {
    for tenant in tenants {
        crowd(tenant, deadline).with_context(|| format!("crowding {}", tenant.guest))?;
    }
    Ok(())
}

fn crowd(tenant: &Tenant, deadline: Instant) -> Result<()> {
    let peers = (0..CROWD)
        .map(|_| Peer::connect(&tenant.echo, deadline))
        .collect::<Result<Vec<_>>>()?;
    let answered = on_threads(peers.into_iter().map(|peer| {
        move || {
            let body = peer.pattern(TEXT_BYTES);
            peer.send(&body)?;
            peer.expect(&body)?;
            Ok(peer)
        }
    }));
    // All of these stay open until every area is taken, so the others have to wait for one.
    let held = (0..AREAS)
        .map(|_| next_of(&answered))
        .collect::<Result<Vec<_>>>()?;
    for peer in &held {
        peer.stop_sending()?;
    }
    for peer in &held {
        peer.expect_end()?;
    }
    for _ in AREAS..CROWD {
        next_of(&answered)?.finish()?;
    }
    Ok(())
}

fn on_threads<T: Send + 'static>(
    jobs: impl Iterator<Item = impl FnOnce() -> Result<T> + Send + 'static>,
) -> Receiver<Result<T>> {
    let (sender, receiver) = mpsc::channel();
    for job in jobs {
        let sender = sender.clone();
        std::thread::spawn(move || sender.send(job()));
    }
    receiver
}

fn next_of<T>(results: &Receiver<Result<T>>) -> Result<T> {
    results.recv().context("a connection's thread panicked")?
}

// Sends and reads at once, since a long body fills every buffer on the way.
fn echo(tenant: &Tenant, length: usize, deadline: Instant) -> Result<()> {
    let peer = Peer::connect(&tenant.echo, deadline)?;
    let body = peer.pattern(length);
    std::thread::scope(|scope| {
        let sender = scope.spawn(|| peer.send(&body).and_then(|()| peer.stop_sending()));
        let received = peer.expect(&body).and_then(|()| peer.expect_end());
        if received.is_err() {
            let _ = peer.stream.shutdown(Shutdown::Both);
        }
        let sent = sender
            .join()
            .map_err(|_| anyhow!("the sending thread panicked"))?;
        received.and(sent)
    })
    .with_context(|| format!("echoing {length} bytes through {}", tenant.guest))
}

struct Peer {
    stream: TcpStream,
    deadline: Instant,
    // Its two ports, so no other open connection has the same.
    seed: u64,
}

impl Peer {
    fn connect(to: &Forward, deadline: Instant) -> Result<Self> {
        let stream = to.connect(deadline)?;
        stream.set_nodelay(true)?;
        let seed = u64::from(stream.local_addr()?.port()) << 16 | u64::from(to.door.port());
        Ok(Self {
            stream,
            deadline,
            seed,
        })
    }

    fn pattern(&self, length: usize) -> Vec<u8> {
        let mut state = self.seed;
        let mut bytes = Vec::with_capacity(length + 8);
        while bytes.len() < length {
            state = state.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mixed = (state ^ (state >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            bytes.extend((mixed ^ (mixed >> 27)).to_le_bytes());
        }
        bytes.truncate(length);
        for chunk in bytes.chunks_exact_mut(MARKED_BYTES) {
            chunk[..MARKER.len()].copy_from_slice(&MARKER);
        }
        bytes
    }

    fn send(&self, bytes: &[u8]) -> Result<()> {
        self.stream.set_write_timeout(Some(left(self.deadline)))?;
        (&self.stream)
            .write_all(bytes)
            .map_err(|error| explain(error, &format!("sending {} bytes", bytes.len())))
    }

    fn stop_sending(&self) -> Result<()> {
        self.stream
            .shutdown(Shutdown::Write)
            .context("closing the sending side")
    }

    fn read(&self, into: &mut [u8]) -> io::Result<usize> {
        self.stream.set_read_timeout(Some(left(self.deadline)))?;
        (&self.stream).read(into)
    }

    fn wait_for_bytes(&self) -> Result<()> {
        self.stream.set_read_timeout(Some(left(self.deadline)))?;
        let waiting = self
            .stream
            .peek(&mut [0])
            .map_err(|error| explain(error, "waiting for the first byte"))?;
        ensure!(waiting != 0, "the connection ended before the first byte");
        Ok(())
    }

    fn expect(&self, body: &[u8]) -> Result<()> {
        let mut buffer = [0; 16 << 10];
        let mut rest = body;
        while !rest.is_empty() {
            let at = body.len() - rest.len();
            let room = rest.len().min(buffer.len());
            let count = self
                .read(&mut buffer[..room])
                .map_err(|error| explain(error, &format!("reading byte {at} of {}", body.len())))?;
            ensure!(
                count != 0,
                "the connection ended after {at} of {} bytes",
                body.len()
            );
            let (expected, after) = rest.split_at(count);
            let wrong = expected.iter().zip(&buffer).position(|(a, b)| a != b);
            if let Some(wrong) = wrong {
                bail!("byte {} of {} is wrong", at + wrong, body.len());
            }
            rest = after;
        }
        Ok(())
    }

    fn expect_end(&self) -> Result<()> {
        let count = self
            .read(&mut [0])
            .map_err(|error| explain(error, "waiting for the end"))?;
        ensure!(count == 0, "a byte came after the last one");
        Ok(())
    }

    // The end of a connection that carried no more bytes, however the guest ended it.
    fn expect_any_end(&self) -> Result<()> {
        let read = self.read(&mut [0]);
        ensure!(is_ended(&read), "no end came, but {read:?}");
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        self.stop_sending()?;
        self.expect_end()
    }
}

// Never zero, which a socket would take for no limit.
fn left(deadline: Instant) -> Duration {
    deadline
        .saturating_duration_since(Instant::now())
        .max(Duration::from_millis(1))
}

fn is_ended(read: &io::Result<usize>) -> bool {
    match read {
        Ok(count) => *count == 0,
        Err(error) => matches!(
            error.kind(),
            io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::BrokenPipe
        ),
    }
}

fn is_late(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

fn explain(error: io::Error, doing: &str) -> Error {
    if is_late(&error) {
        anyhow!("{doing}: the connection hung until its deadline")
    } else {
        Error::new(error).context(doing.to_owned())
    }
}
