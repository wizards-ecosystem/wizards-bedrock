mod client;
mod hub;
mod judge;
mod machine;

use core::net::Ipv4Addr;
use core::time::Duration;
use std::fs::File;
use std::net::UdpSocket;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::time::Instant;

use anyhow::{Context, Error, Result, anyhow, bail, ensure};
use native_abi::witness::takeover::Standby;
use net_core::wire::ethernet::MacAddress;
use takeover::{Arbiter, Ask};

use self::client::{Order, Word};
use self::hub::Hub;
use self::machine::Guest;
use super::Installation;
use crate::cargo::Profile;
use crate::image::{self, Kernel};
use crate::paths::{Paths, RunDirectory, TAKEOVER_BINARY};

const HOST: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 1);
const ARBITER_PORT: u16 = 7101;
const SERVICE: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 2);
const SERVICE_PORT: u16 = 7;
const SERVICE_HARDWARE: MacAddress = MacAddress([0x02, 0x42, 0x54, 0x4b, 0, 2]);

// For each step of the check, and long past what a step takes.
const STEP: Duration = Duration::from_secs(120);
// Running time after the last report, so a panic or a stray claim it caused shows.
const SETTLE: Duration = Duration::from_secs(2);

pub(crate) fn check(paths: &Paths, seed: Option<u64>) -> Result<()> {
    super::require_kvm()?;
    let seed = match seed {
        Some(seed) => seed,
        None => getrandom::u64().map_err(|error| anyhow!("drawing a seed: {error}"))?,
    };
    let run = RunDirectory::create(paths)?;
    image::build_with_program(
        paths,
        Profile::Release,
        Kernel::ShippedOnKvm,
        TAKEOVER_BINARY,
        &run.image(),
        None,
    )?;
    let status = Command::new("python3")
        .arg(paths.root().join("tools/qemu/network-tap.py"))
        .args(["host", &HOST.to_string()])
        .arg(std::env::current_exe().context("finding this program")?)
        .arg(crate::cli::TAKEOVER_NETWORK)
        .arg(run.image())
        .arg(seed.to_string())
        .status()
        .context("entering a network namespace")?;
    ensure!(
        status.success(),
        "the takeover check failed; `cargo xtask takeover-check --seed={seed}` draws the same again"
    );
    Ok(())
}

// Runs in the namespace `check` enters, whose own network ends at this process's standard input.
pub(crate) fn within_namespace(paths: &Paths, image: &Path, seed: u64) -> Result<()> {
    println!("[xtask] takeover: seed {seed}");
    let mut draw = Draw(seed);
    let (faults, found) = mpsc::channel();
    let hub = Hub::open(tap()?, &mut draw, faults.clone())?;
    let door = UdpSocket::bind((HOST, ARBITER_PORT)).context("binding the arbiter")?;
    watch(&faults, "the arbiter", move || arbitrate(&door));
    let (orders, taken) = mpsc::channel();
    let (told, words) = mpsc::channel();
    let mut check = Check {
        paths,
        image,
        installation: Installation::locate()?.on_kvm(),
        hub,
        guests: Vec::new(),
        found,
        orders,
        words,
    };

    check.launch()?;
    check.until("machine 1 to be granted term 1", |check| {
        Ok(check.guests[0].term() == Some(1))
    })?;
    let draw = Draw(draw.next());
    watch(&faults, "the client", move || {
        client::converse(draw, &taken, &told)
    });
    let Word::Connected = check.hear("the client to connect")? else {
        bail!("the client spoke before it was connected");
    };
    let alone = check.measure()?;

    check.launch()?;
    check.until("machine 2 to follow", |check| {
        Ok(check.guests[1].follows().is_some())
    })?;
    let paired = check.measure()?;
    let kind = check.guests[1]
        .follows()
        .context("machine 2 followed no longer once the delay was measured")?;

    ensure!(
        check.hub.term_of(0)? == check.hub.newest_term()?,
        "the pair split and nothing was taken away"
    );

    check.order(Order::Finish)?;
    let Word::Finished(state) = check.hear("the client's connection to end")? else {
        bail!("the client did not say what state it ended in");
    };
    let holder = check.hub.holder()?.context("no machine holds a term")?;
    check.until("the survivor to replay its log", |check| {
        Ok(check.guests[holder].has_ended())
    })?;
    check.settle()?;
    check.conclude(holder, state)?;

    report_processor()?;
    println!("[xtask] takeover: alone, {alone}");
    println!(
        "[xtask] takeover: with a standby that {}, {paired}",
        describe(kind)
    );
    println!("[xtask] one connection was served alone and by a pair, and its log replayed");
    Ok(())
}

struct Check<'a> {
    paths: &'a Paths,
    image: &'a Path,
    installation: Installation,
    hub: Arc<Hub>,
    guests: Vec<Guest>,
    found: Receiver<Error>,
    orders: Sender<Order>,
    words: Receiver<Word>,
}

impl Check<'_> {
    fn launch(&mut self) -> Result<()> {
        let backend = self.hub.attach()?;
        let number = self.guests.len() + 1;
        self.guests.push(Guest::launch(
            self.paths,
            self.image,
            &self.installation,
            &backend,
            number,
        )?);
        Ok(())
    }

    // Takes what the machines and the threads have to say, and fails at the first fault.
    fn step(&mut self) -> Result<()> {
        if let Ok(fault) = self.found.try_recv() {
            return Err(fault);
        }
        for (index, guest) in self.guests.iter_mut().enumerate() {
            while let Some(report) = guest.next()? {
                let term = self.hub.term_of(index)?;
                guest.take(report, term)?;
            }
        }
        Ok(())
    }

    fn until(&mut self, what: &str, mut is_done: impl FnMut(&Self) -> Result<bool>) -> Result<()> {
        let started = Instant::now();
        while !is_done(self)? {
            self.step()?;
            if started.elapsed() > STEP {
                for guest in &mut self.guests {
                    guest.report_hang();
                }
                bail!("waited {} seconds for {what}", STEP.as_secs());
            }
        }
        println!(
            "[xtask] takeover: {what} took {} ms",
            started.elapsed().as_millis()
        );
        Ok(())
    }

    fn hear(&mut self, what: &str) -> Result<Word> {
        let mut heard = None;
        self.until(what, |check| {
            match check.words.try_recv() {
                Ok(word) => heard = Some(word),
                // The reason is on its way through `found`.
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => {}
            }
            Ok(heard.is_some())
        })?;
        heard.context("the client said nothing")
    }

    fn order(&self, order: Order) -> Result<()> {
        self.orders
            .send(order)
            .map_err(|_| anyhow!("the client has ended"))
    }

    fn measure(&mut self) -> Result<client::Delay> {
        self.order(Order::Measure)?;
        match self.hear("the client to measure the delay")? {
            Word::Measured(delay) => Ok(delay),
            Word::Connected | Word::Finished(_) => bail!("the client did not measure the delay"),
        }
    }

    fn settle(&mut self) -> Result<()> {
        let until = Instant::now() + SETTLE;
        while Instant::now() < until {
            self.step()?;
        }
        Ok(())
    }

    fn conclude(&self, holder: usize, state: u64) -> Result<()> {
        let served = &self.guests[holder].served;
        ensure!(
            !served.is_empty(),
            "the server on machine {} did not end",
            holder + 1
        );
        let given: Vec<u64> = self.guests.iter().flat_map(Guest::given).collect();
        let taken: Vec<u64> = self.guests.iter().flat_map(Guest::taken).collect();
        for guest in &self.guests {
            for &ended in &guest.served {
                ensure!(
                    ended == state,
                    "a server on machine {} ended in state {ended:012x}, the client in {state:012x}",
                    guest.number
                );
            }
        }
        ensure!(!taken.is_empty(), "no standby reported a digest");
        for digest in &taken {
            ensure!(
                given.contains(digest),
                "a standby had the digest {digest:012x}, which no primary reported"
            );
        }
        println!(
            "[xtask] takeover: {} digests of a primary, {} of a standby, all known to a primary",
            given.len(),
            taken.len()
        );
        Ok(())
    }
}

const fn describe(standby: Standby) -> &'static str {
    match standby {
        Standby::Replays => "replays as it receives",
        Standby::Keeps => "only keeps the log",
    }
}

fn report_processor() -> Result<()> {
    let text = std::fs::read_to_string("/proc/cpuinfo").context("reading the host's processor")?;
    let models = text
        .lines()
        .filter_map(|line| line.strip_prefix("model name"));
    let model = models.clone().next().unwrap_or_default();
    println!(
        "[xtask] takeover: host with {} of {}",
        models.count(),
        model.trim_start_matches([' ', '\t', ':'])
    );
    Ok(())
}

// Runs a thread whose failure fails the check.
fn watch(
    faults: &Sender<Error>,
    name: &'static str,
    run: impl FnOnce() -> Result<()> + Send + 'static,
) {
    let faults = faults.clone();
    std::thread::spawn(move || {
        if let Err(fault) = run() {
            // The check has ended when nobody listens.
            let _ = faults.send(fault.context(name));
        }
    });
}

fn arbitrate(door: &UdpSocket) -> Result<()> {
    let mut arbiter = Arbiter::default();
    let mut newest = 0;
    let mut datagram = [0; 2048];
    loop {
        let (length, from) = door.recv_from(&mut datagram).context("reading a request")?;
        let ask = Ask::decode(&datagram[..length])
            .with_context(|| format!("reading the request of {from}"))?;
        let Some(grant) = arbiter.ask(ask) else {
            continue;
        };
        if grant.term > newest {
            newest = grant.term;
            println!("[xtask] takeover: term {newest} goes to {}", from.ip());
        }
        door.send_to(&grant.encode(), from)
            .with_context(|| format!("answering {from}"))?;
    }
}

#[cfg(unix)]
fn tap() -> Result<File> {
    use std::os::fd::AsFd;

    let tap = std::io::stdin()
        .as_fd()
        .try_clone_to_owned()
        .context("taking the TAP interface from standard input")?;
    Ok(tap.into())
}

#[cfg(not(unix))]
fn tap() -> Result<File> {
    bail!("a TAP interface needs a Linux host")
}

// SplitMix64: a seed gives the same draws again.
struct Draw(u64);

impl Draw {
    const fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut word = self.0;
        word = (word ^ (word >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        word = (word ^ (word >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        word ^ (word >> 31)
    }

    const fn below(&mut self, bound: u64) -> u64 {
        self.next() % bound
    }
}
