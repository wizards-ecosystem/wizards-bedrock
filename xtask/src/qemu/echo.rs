use core::net::{Ipv4Addr, SocketAddr};
use core::time::Duration;
use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc::{self, Receiver};
use std::thread::JoinHandle;
use std::time::Instant;

use anyhow::{Context, Error, Result, anyhow, bail, ensure};
use boot_record::Record;
use net_core::stack::RECEIVE_BYTES;
use socket_abi::{AREAS, TEXT_BYTES};

use super::{
    BlockFixture, Control, Event, Installation, Machine, Nic, Processors, Remapping, serial,
};
use crate::cargo::Profile;
use crate::image::{self, Kernel};
use crate::paths::{NETWORK_BINARY, Paths, RunDirectory};

const TENANTS: [Ipv4Addr; 2] = [Ipv4Addr::new(10, 0, 2, 65), Ipv4Addr::new(10, 0, 2, 66)];
const ECHO_PORT: u16 = 7;
const CLOSED_PORT: u16 = 9;

// For one machine, from its launch to its last connection.
const DEADLINE: Duration = Duration::from_secs(300);
// A connection that meets the deadline has this long to say which one it was.
const GRACE: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(50);
// Running time after the last connection, so a panic it caused shows.
const SETTLE: Duration = Duration::from_secs(2);
const RETRY: Duration = Duration::from_millis(200);
// QEMU ends a connection that the guest leaves unanswered after 75 seconds, which is no refusal.
const REFUSAL: Duration = Duration::from_secs(30);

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
const CROWD: usize = AREAS + AREAS / 2;

type Scenario = fn(&[Tenant], Instant) -> Result<()>;
const SCENARIOS: [(&str, Scenario); 6] = [
    ("every size", every_size),
    ("half closes", half_closes),
    ("resets", resets),
    ("refusals", refusals),
    ("both tenants at once", both_at_once),
    ("more connections than areas", crowds),
];

// The guest's address and the host's ends of the two ports forwarded to it.
#[derive(Clone, Copy)]
struct Tenant {
    guest: Ipv4Addr,
    echo: SocketAddr,
    closed: SocketAddr,
}

pub(crate) fn check(paths: &Paths) -> Result<()> {
    let run = RunDirectory::create(paths)?;
    image::build_with_program(
        paths,
        Profile::Release,
        Kernel::Shipped,
        NETWORK_BINARY,
        &run.image(),
        None,
    )?;
    for (card, nic) in [("VirtIO", Nic::Virtio), ("82574L", Nic::E1000e)] {
        exercise(&run, nic).with_context(|| format!("echoing over the {card} card"))?;
        println!("[xtask] both tenants echoed every byte over the {card} card");
    }
    Ok(())
}

fn exercise(run: &RunDirectory, nic: Nic) -> Result<()> {
    let mut backend = "user,id=wizardnet,ipv6=off,restrict=on".to_owned();
    for guest in TENANTS {
        for port in [ECHO_PORT, CLOSED_PORT] {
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
    for guest in TENANTS {
        tenants.push(Tenant {
            guest,
            echo: forwarded(&forwards, guest, ECHO_PORT)?,
            closed: forwarded(&forwards, guest, CLOSED_PORT)?,
        });
    }
    let traffic = std::thread::spawn(move || converse(&tenants, deadline));
    watch(&mut machine, traffic, deadline)
}

fn forwarded(forwards: &str, guest: Ipv4Addr, port: u16) -> Result<SocketAddr> {
    let (guest, port) = (guest.to_string(), port.to_string());
    forwards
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
        .with_context(|| format!("QEMU lists no host port for {guest}:{port}: {forwards}"))
}

// Nothing in the guest ends by itself, so any ending is a failure and the host ends the machine.
fn watch(machine: &mut Machine, traffic: JoinHandle<Result<()>>, deadline: Instant) -> Result<()> {
    let mut until = deadline + GRACE;
    let mut settling = false;
    loop {
        if !settling && traffic.is_finished() {
            settling = true;
            until = Instant::now() + SETTLE;
        }
        match machine.next(until.min(Instant::now() + POLL))? {
            Event::Line(line) => {
                serial::require_no_panic(&line, "network service")?;
                ensure!(!line.contains("iommu: fault"), "{line}");
                if let Some(Record::Exit(_) | Record::Fault(_)) = serial::read_record(&line)? {
                    bail!("a program of the network service ended: {line}");
                }
            }
            Event::Exited(status) => bail!("QEMU exited while the tenants served ({status})"),
            Event::TimedOut if Instant::now() < until => {}
            Event::TimedOut if settling => break,
            Event::TimedOut => {
                machine.report_hang();
                bail!(
                    "the connections did not finish within {} seconds",
                    DEADLINE.as_secs()
                );
            }
        }
    }
    traffic
        .join()
        .map_err(|_| anyhow!("the traffic thread panicked"))?
        .inspect_err(|_| machine.report_hang())
}

fn converse(tenants: &[Tenant], deadline: Instant) -> Result<()> {
    for tenant in tenants {
        wait_for_service(tenant, deadline)
            .with_context(|| format!("waiting for {} to serve", tenant.guest))?;
    }
    for (name, scenario) in SCENARIOS {
        let started = Instant::now();
        scenario(tenants, deadline).with_context(|| format!("trying {name}"))?;
        println!(
            "[xtask] echo: {name} in {} ms",
            started.elapsed().as_millis()
        );
    }
    Ok(())
}

// The guest does not tell when its listener opens, and refuses every connection until then.
fn wait_for_service(tenant: &Tenant, deadline: Instant) -> Result<()> {
    while Instant::now() < deadline {
        let peer = Peer::connect(tenant.echo, deadline)?;
        let sent = [1];
        let mut answer = [0];
        let read = (&peer.stream)
            .write_all(&sent)
            .and_then(|()| peer.read(&mut answer));
        if !is_ended(&read) {
            read.map_err(|error| explain(error, "waiting for the first byte"))?;
            ensure!(answer == sent, "the first byte came back as {}", answer[0]);
            return peer.finish();
        }
        std::thread::sleep(RETRY);
    }
    bail!("the guest refused every connection")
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
        let peer = Peer::connect(tenant.echo, deadline)?;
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
            let peer = Peer::connect(tenant.echo, deadline)?;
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

// QEMU accepts for the guest, so a refusal shows as an end before any byte.
fn refusals(tenants: &[Tenant], deadline: Instant) -> Result<()> {
    for tenant in tenants {
        let peer = Peer::connect(tenant.closed, deadline.min(Instant::now() + REFUSAL))?;
        let read = peer.read(&mut [0]);
        if !is_ended(&read) {
            read.map_err(|error| explain(error, "waiting for a refusal"))
                .and_then(|_| bail!("a port without a listener sent a byte"))
                .with_context(|| format!("connecting to {} port {CLOSED_PORT}", tenant.guest))?;
        }
    }
    Ok(())
}

fn both_at_once(tenants: &[Tenant], deadline: Instant) -> Result<()> {
    let workers = (0..WORKERS).flat_map(|first| tenants.iter().map(move |&tenant| (first, tenant)));
    let ended = on_threads(workers.map(|(first, tenant)| {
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
        .map(|_| Peer::connect(tenant.echo, deadline))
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
    let peer = Peer::connect(tenant.echo, deadline)?;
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
    fn connect(to: SocketAddr, deadline: Instant) -> Result<Self> {
        let stream = TcpStream::connect_timeout(&to, left(deadline))
            .map_err(|error| explain(error, "connecting to QEMU's forwarded port"))?;
        stream.set_nodelay(true)?;
        let seed = u64::from(stream.local_addr()?.port()) << 16 | u64::from(to.port());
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

fn explain(error: io::Error, doing: &str) -> Error {
    match error.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => {
            anyhow!("{doing}: the connection hung until its deadline")
        }
        _ => Error::new(error).context(doing.to_owned()),
    }
}
