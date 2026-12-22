mod client;
mod hub;
mod judge;
mod link;
pub(crate) mod loss;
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
use self::hub::{Hub, Strike};
use self::loss::{End, Loss, Planned, Point, Toll};
use self::machine::Guest;
use super::Installation;
use crate::cargo::Profile;
use crate::image::{self, Kernel};
use crate::paths::{Paths, RunDirectory, TAKEOVER_BINARY};

const HOST: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 1);
const ARBITER_PORT: u16 = 7101;
const LINK_PORT: u16 = 7100;
const SERVICE: Ipv4Addr = Ipv4Addr::new(10, 77, 0, 2);
const SERVICE_PORT: u16 = 7;
const SERVICE_HARDWARE: MacAddress = MacAddress([0x02, 0x42, 0x54, 0x4b, 0, 2]);

const STEP: Duration = Duration::from_secs(120);
const SETTLE: Duration = Duration::from_secs(2);
// No machine of a pair that is whole waits so long for a word before it asks for the next term.
const PATIENCE: Duration = Duration::from_secs(5);
const LONGEST_LAST_MS: u64 = 300;
// By then one kind of standby has not been drawn in one check of 2000.
const MOST_STANDBYS: usize = 12;

pub(crate) fn check(paths: &Paths, seed: Option<u64>, loss: Option<Loss>) -> Result<()> {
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
        .args(loss.map(Loss::name))
        .status()
        .context("entering a network namespace")?;
    ensure!(
        status.success(),
        "the takeover check failed; `--seed={seed}` draws the same losses again"
    );
    Ok(())
}

pub(crate) fn within_namespace(
    paths: &Paths,
    image: &Path,
    seed: u64,
    loss: Option<Loss>,
) -> Result<()> {
    let kinds = loss.map_or_else(|| Loss::ALL.to_vec(), |loss| vec![loss]);
    println!("[xtask] takeover: seed {seed}");
    let mut draw = Draw(seed);
    let (faults, found) = mpsc::channel();
    let hub = Hub::open(tap()?, faults.clone())?;
    let door = UdpSocket::bind((HOST, ARBITER_PORT)).context("binding the arbiter")?;
    watch(&faults, "the arbiter", move || arbitrate(&door));
    let (orders, taken) = mpsc::channel();
    let (told, words) = mpsc::channel();
    let mut check = Check {
        paths,
        image,
        installation: Installation::locate()?.on_kvm(),
        hub: Arc::clone(&hub),
        guests: Vec::new(),
        found,
        orders,
        words,
        kinds,
        toll: Toll::default(),
        delays: Vec::new(),
        course: "before any loss".to_owned(),
        terms: 1,
    };

    check.launch()?;
    check.until("machine 1 to be granted term 1", |check| {
        Ok(check.guests[0].term() == Some(1))
    })?;
    let client = Draw(draw.next());
    watch(&faults, "the client", move || {
        client::converse(client, hub, &taken, &told)
    });
    let Word::Connected = check.hear("the client to connect")? else {
        bail!("the client spoke before it was connected");
    };
    let outcome = check.run(&mut draw);
    outcome.with_context(|| check.course.clone())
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
    kinds: Vec<Loss>,
    toll: Toll,
    delays: Vec<(String, Option<Standby>)>,
    // Where the check is, for a fault it finds.
    course: String,
    // The newest term that the losses so far explain.
    terms: u64,
}

impl Check<'_> {
    fn run(&mut self, draw: &mut Draw) -> Result<()> {
        let is_whole = self.kinds.len() == Loss::ALL.len();
        let mut more = Draw(draw.next());
        let mut planned = loss::plan(&self.kinds, draw);
        let last = (draw.below(2) == 0).then(|| {
            (draw.below(2) == 0).then(|| Duration::from_millis(draw.below(LONGEST_LAST_MS)))
        });
        self.join()?;
        if is_whole {
            self.measure_with_each(take_standby(&mut planned)?, &mut more)?;
            // A primary that was a standby itself loses the other one.
            let later = take_standby(&mut planned)?;
            let first = planned
                .iter()
                .position(|planned| planned.loss == Loss::PrimaryKilled)
                .context("no primary is to be killed")?;
            let left = (planned.len() - first) as u64;
            planned.insert(first + 1 + draw.below(left) as usize, later);
        }
        for planned in planned {
            self.lose(planned)?;
        }

        self.require_pair()?;
        self.order(Order::Finish)?;
        let Word::Finished(state) = self.hear("the client's connection to end")? else {
            bail!("the client did not say what state it ended in");
        };
        if let Some(delay) = last {
            self.lose_last(delay)?;
        }
        let holder = self.holder()?;
        self.until("the survivor to replay its log", |check| {
            Ok(check.guests[holder].has_ended())
        })?;
        self.settle(SETTLE)?;
        self.conclude(holder, state)?;
        self.toll.conclude(&self.kinds)?;
        report_processor()?;
        for (delay, _) in &self.delays {
            println!("[xtask] takeover: {delay}");
        }
        println!(
            "[xtask] one connection outlived {} losses, and the log of its server replayed",
            self.toll.count()
        );
        Ok(())
    }

    fn measure_with_each(&mut self, first: Planned, draw: &mut Draw) -> Result<()> {
        let mut next = first;
        loop {
            let (primary, term) = (self.holder()?, self.term()?);
            let standby = self.follower(term).context("no machine follows")?;
            let kind = self.guests[standby].follows(term);
            if !self.delays.iter().any(|(_, known)| *known == kind) {
                self.measure(primary, kind)?;
            }
            let known = self.delays.iter().filter(|(_, kind)| kind.is_some());
            if known.count() == 2 && self.toll.count() != 0 {
                return Ok(());
            }
            ensure!(
                self.toll.count() < MOST_STANDBYS,
                "{MOST_STANDBYS} standbys were all of one kind"
            );
            self.lose(next)?;
            next = loss::one_more_standby(draw);
        }
    }

    fn measure(&mut self, primary: usize, standby: Option<Standby>) -> Result<()> {
        self.order(Order::Measure)?;
        let Word::Measured(delay) = self.hear("the client to measure the delay")? else {
            bail!("the client did not measure the delay");
        };
        let term = self.term()?;
        ensure!(
            self.holder()? == primary && self.follower(term).is_some() == standby.is_some(),
            "the pair split and nothing was taken away"
        );
        let company = match standby {
            None => "alone",
            Some(Standby::Replays) => "with a standby that replays as it receives",
            Some(Standby::Keeps) => "with a standby that only keeps the log",
        };
        self.delays.push((
            format!("machine {} {company}: {delay}", primary + 1),
            standby,
        ));
        Ok(())
    }

    fn join(&mut self) -> Result<()> {
        self.launch()?;
        self.until_followed(self.guests.len() - 1)
    }

    fn until_followed(&mut self, machine: usize) -> Result<()> {
        self.until(&format!("machine {} to follow", machine + 1), |check| {
            let term = check.term()?;
            Ok(check.guests[machine].follows(term).is_some())
        })
    }

    fn holder(&self) -> Result<usize> {
        self.hub.holder()?.context("no machine holds a term")
    }

    fn term(&self) -> Result<u64> {
        self.hub.newest_term()?.context("no term was granted")
    }

    fn follower(&self, term: u64) -> Option<usize> {
        self.guests
            .iter()
            .position(|guest| !guest.is_gone() && guest.follows(term).is_some())
    }

    fn require_pair(&self) -> Result<()> {
        let term = self.term()?;
        ensure!(
            term == self.terms && !self.hub.is_contested()? && self.follower(term).is_some(),
            "the pair split and nothing was taken away: the losses explain term {}, and term {term} \
             was granted",
            self.terms
        );
        Ok(())
    }

    fn lose(&mut self, planned: Planned) -> Result<()> {
        self.require_pair()?;
        let (primary, term) = (self.holder()?, self.term()?);
        let standby = self.follower(term).context("no machine follows")?;
        let Planned {
            loss, point, end, ..
        } = planned;
        let delivery = if planned.is_service_shared {
            "to every machine"
        } else {
            "as a switch would"
        };
        self.course = format!(
            "at loss {}, {} {} {}, with machine {} as primary and {} as standby, the service's \
             frames carried {delivery}",
            self.toll.count() + 1,
            loss.name(),
            point.describe(),
            end.describe(),
            primary + 1,
            standby + 1
        );
        println!("[xtask] takeover: {}", self.course);
        let strike = self.strike(planned, primary, standby);
        self.order(Order::Lose(strike))?;
        self.until("the loss to fall", |check| Ok(check.fallen_at()?.is_some()))?;
        match end {
            End::Never => {}
            End::Granted => self.until("the loss to end with the next grant", |check| {
                let strike = check.hub.strike_at_hand()?;
                Ok(strike.is_some_and(|strike| strike.has_ended))
            })?,
            End::Answered(time) => {
                self.until_answered()?;
                self.settle(time)?;
                self.hub.end_loss()?;
            }
            End::After(time) => {
                let fallen_at = self.fallen_at()?.context("no loss fell")?;
                self.settle(time.saturating_sub(fallen_at.elapsed()))?;
                self.hub.end_loss()?;
            }
        }
        // One that ends so early may leave the pair as it was.
        let is_open = matches!(end, End::After(_));
        if is_open {
            let ended_at = Instant::now();
            self.until("the pair to go on or part", |check| {
                Ok(!check.hub.is_contested()?
                    && (check.term()? != term || ended_at.elapsed() > PATIENCE))
            })?;
        } else {
            self.until_answered()?;
        }
        if !is_open || self.term()? != term {
            self.terms = term + 1;
        }
        let holder = self.holder()?;
        let expected = match loss {
            _ if is_open => holder,
            Loss::PrimaryKilled | Loss::PrimaryCutOff | Loss::PrimaryStopped => standby,
            Loss::StandbyKilled | Loss::StandbyStopped => primary,
            Loss::LinkCut => holder,
        };
        ensure!(
            holder == expected,
            "machine {} holds the newest term, and it was the one taken away",
            holder + 1
        );
        if loss.is_final() {
            if loss == Loss::StandbyKilled && self.is_to_be_timed_alone() {
                self.mend(planned)?;
                self.measure(primary, None)?;
                return self.join();
            }
            self.join()?;
        } else {
            let other = if holder == primary { standby } else { primary };
            let terms = self.terms;
            self.until(
                &format!(
                    "machine {} to give up what it had before term {terms}",
                    other + 1
                ),
                |check| Ok(check.guests[other].is_past(terms)),
            )?;
            self.until_followed(other)?;
        }
        self.require_pair()?;
        self.mend(planned)
    }

    fn is_to_be_timed_alone(&self) -> bool {
        !self.delays.is_empty() && self.delays.iter().all(|(_, kind)| kind.is_some())
    }

    fn strike(&mut self, planned: Planned, primary: usize, standby: usize) -> Strike {
        let victim = match planned.loss {
            Loss::PrimaryKilled | Loss::PrimaryStopped => Some(primary),
            Loss::StandbyKilled | Loss::StandbyStopped => Some(standby),
            Loss::LinkCut | Loss::PrimaryCutOff => None,
        };
        if planned.loss.is_final()
            && let Some(victim) = victim
        {
            self.guests[victim].doom();
        }
        Strike {
            planned,
            primary,
            standby,
            process: victim.map(|victim| self.guests[victim].process()),
            term: self.terms,
            fallen_at: None,
            has_ended: false,
        }
    }

    fn fallen_at(&self) -> Result<Option<Instant>> {
        let strike = self.hub.strike_at_hand()?;
        Ok(strike.and_then(|strike| strike.fallen_at))
    }

    fn until_answered(&mut self) -> Result<()> {
        self.until("the service to answer after the loss", |check| {
            check.hub.has_recovered()
        })
    }

    // The client counts the loss as over from here on.
    fn mend(&mut self, planned: Planned) -> Result<()> {
        self.hub.mend()?;
        let Word::Recovered(silence) = self.hear("the client to be answered")? else {
            bail!("the client did not say how it fared");
        };
        println!(
            "[xtask] takeover: the client went {} ms without an answer",
            silence.as_millis()
        );
        self.toll.add(planned, silence);
        Ok(())
    }

    fn lose_last(&mut self, delay: Option<Duration>) -> Result<()> {
        let (primary, term) = (self.holder()?, self.term()?);
        let standby = self.follower(term).context("no machine follows")?;
        self.course = format!(
            "at the end, machine {} killed {}, with machine {} as standby",
            primary + 1,
            delay.map_or_else(
                || "once the standby had the last checkpoint".to_owned(),
                |delay| format!("{} ms after the connection", delay.as_millis())
            ),
            standby + 1
        );
        println!("[xtask] takeover: {}", self.course);
        match delay {
            Some(delay) => self.settle(delay)?,
            None => self.until("the standby to have the last checkpoint", |check| {
                let last = check.guests[primary].last_digest();
                Ok(last.is_some_and(|last| check.guests[standby].has(last)))
            })?,
        }
        self.require_pair()?;
        let planned = Planned {
            loss: Loss::PrimaryKilled,
            point: Point::Idle,
            end: End::Never,
            is_service_shared: true,
        };
        let strike = self.strike(planned, primary, standby);
        self.hub.arm(strike)?;
        self.until("the primary to be killed", |check| check.hub.strike_now())?;
        self.terms = term + 1;
        self.until("the survivor to be granted the next term", |check| {
            Ok(check.guests[standby].term() == Some(check.terms))
        })
    }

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

    fn settle(&mut self, time: Duration) -> Result<()> {
        let until = Instant::now() + time;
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
        ensure!(
            self.kinds.len() < Loss::ALL.len()
                || self
                    .guests
                    .iter()
                    .flat_map(|guest| &guest.reached)
                    .any(|digest| given.contains(digest)),
            "no replay of a standby reached a checkpoint of a primary"
        );
        let mut excused = Vec::new();
        for guest in &self.guests {
            for &(term, count) in &guest.takeovers {
                let primary = self.hub.holder_of(term)?.context("nobody held a term")?;
                let primary = &self.guests[primary];
                if primary.is_doomed() {
                    excused.extend(guest.unconfirmed(count, primary));
                }
            }
        }
        let mut lost = 0;
        for digest in &taken {
            if !given.contains(digest) {
                ensure!(
                    excused.contains(digest),
                    "a standby had the digest {digest:012x}, which no primary reported"
                );
                lost += 1;
            }
        }
        ensure!(lost < taken.len(), "no digest of a standby was a primary's");
        println!(
            "[xtask] takeover: {} digests of a primary, {} of a standby, {lost} of them lost with \
             the primary",
            given.len(),
            taken.len()
        );
        Ok(())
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

fn take_standby(planned: &mut Vec<Planned>) -> Result<Planned> {
    let index = planned
        .iter()
        .position(|planned| planned.loss == Loss::StandbyKilled)
        .context("no standby is to be killed")?;
    Ok(planned.remove(index))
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

    fn shuffle<T>(&mut self, items: &mut [T]) {
        for last in (1..items.len()).rev() {
            items.swap(last, self.below(last as u64 + 1) as usize);
        }
    }
}
