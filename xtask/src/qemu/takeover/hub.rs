use core::net::Ipv4Addr;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::net::UdpSocket;
use std::process::Command;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use anyhow::{Context, Error, Result, anyhow, bail, ensure};
use net_core::wire::ethernet;

use super::judge::{Judge, Station};
use super::loss::{End, Loss, Planned, Point};
use super::{SERVICE_HARDWARE, watch};

// The namespace is this check's own, so nothing else takes these ports.
const FIRST_PORT: u16 = 7200;
const LONGEST_FRAME: usize = 2048;

// A machine's own address is this prefix and two bytes of its identity, the first not zero.
const PREFIX: [u8; 4] = [0x02, 0x42, 0x54, 0x4b];

pub(super) struct Hub {
    tap: File,
    state: Mutex<State>,
    faults: Sender<Error>,
}

struct State {
    ports: Vec<Port>,
    stations: HashMap<[u8; 6], Station>,
    is_service_shared: bool,
    // Two machines that reach everybody but each other.
    cut: Option<(usize, usize)>,
    judge: Judge,
    strike: Option<Strike>,
}

struct Port {
    socket: UdpSocket,
    reach: Reach,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reach {
    Whole,
    // Frames for it wait in its socket and none of its own are carried.
    Mute,
    Nobody,
}

#[derive(Clone, Copy, Debug)]
pub(super) struct Strike {
    pub(super) planned: Planned,
    pub(super) primary: usize,
    pub(super) standby: usize,
    pub(super) process: Option<u32>,
    pub(super) term: u64,
    pub(super) fallen_at: Option<Instant>,
    pub(super) has_ended: bool,
}

impl Hub {
    pub(super) fn open(tap: File, faults: Sender<Error>) -> Result<Arc<Self>> {
        let mut reader = tap.try_clone().context("sharing the TAP interface")?;
        let hub = Arc::new(Self {
            tap,
            state: Mutex::new(State {
                ports: Vec::new(),
                stations: HashMap::new(),
                is_service_shared: true,
                cut: None,
                judge: Judge::default(),
                strike: None,
            }),
            faults,
        });
        let carrier = Arc::clone(&hub);
        watch(&hub.faults, "the hub's port to the host", move || {
            let mut frame = [0; LONGEST_FRAME];
            loop {
                let length = reader.read(&mut frame).context("reading a frame")?;
                ensure!(length != 0, "the TAP interface is gone");
                carrier.carry(Station::Host, &frame[..length])?;
            }
        });
        Ok(hub)
    }

    pub(super) fn attach(self: &Arc<Self>) -> Result<String> {
        let mut state = self.state()?;
        let index = state.ports.len();
        let here = FIRST_PORT + 2 * index as u16;
        let there = here + 1;
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, here)).context("binding a hub port")?;
        socket
            .connect((Ipv4Addr::LOCALHOST, there))
            .context("connecting a hub port")?;
        state.ports.push(Port {
            socket: socket.try_clone().context("sharing a hub port")?,
            reach: Reach::Whole,
        });
        drop(state);
        let carrier = Arc::clone(self);
        watch(&self.faults, "the hub's port to a machine", move || {
            let mut frame = [0; LONGEST_FRAME];
            loop {
                match socket.recv(&mut frame) {
                    Ok(length) => carrier.carry(Station::Machine(index), &frame[..length])?,
                    Err(error) if is_absence(&error) => {}
                    Err(error) => return Err(error).context("reading a frame"),
                }
            }
        });
        Ok(format!(
            "dgram,id=wizardnet,local.type=inet,local.host=127.0.0.1,local.port={there},\
             remote.type=inet,remote.host=127.0.0.1,remote.port={here}"
        ))
    }

    pub(super) fn holder(&self) -> Result<Option<usize>> {
        Ok(self.state()?.judge.holder())
    }

    pub(super) fn newest_term(&self) -> Result<Option<u64>> {
        Ok(self.state()?.judge.newest_term())
    }

    pub(super) fn holder_of(&self, term: u64) -> Result<Option<usize>> {
        Ok(self.state()?.judge.holder_of(term))
    }

    pub(super) fn is_contested(&self) -> Result<bool> {
        Ok(self.state()?.judge.is_contested())
    }

    pub(super) fn term_of(&self, machine: usize) -> Result<Option<u64>> {
        Ok(self.state()?.judge.term_of(machine))
    }

    pub(super) fn arm(&self, strike: Strike) -> Result<()> {
        self.state()?.strike = Some(strike);
        Ok(())
    }

    // Falls only if `written` client bytes were carried and exactly `answered` bytes have left.
    pub(super) fn strike(&self, written: u32, answered: usize) -> Result<bool> {
        loop {
            let mut state = self.state()?;
            let (carried, sent) = state.judge.exchanged();
            if carried == written {
                return if sent == answered {
                    state.strike()
                } else {
                    Ok(false)
                };
            }
            drop(state);
            std::thread::yield_now();
        }
    }

    pub(super) fn strike_now(&self) -> Result<bool> {
        self.state()?.strike()
    }

    // Set from when a loss is ordered until the pair is whole again.
    pub(super) fn strike_at_hand(&self) -> Result<Option<Strike>> {
        Ok(self.state()?.strike)
    }

    pub(super) fn mend(&self) -> Result<()> {
        self.state()?.strike = None;
        Ok(())
    }

    pub(super) fn has_recovered(&self) -> Result<bool> {
        let state = self.state()?;
        let lost = state.strike.map_or(0, |strike| strike.term);
        Ok(state.judge.spoken() > lost)
    }

    pub(super) fn end_loss(&self) -> Result<()> {
        self.state()?.end_loss()
    }

    fn state(&self) -> Result<MutexGuard<'_, State>> {
        self.state
            .lock()
            .map_err(|_| anyhow!("a thread of the hub panicked"))
    }

    // One frame at a time, so the judge sees them in the order they arrive in.
    fn carry(&self, from: Station, frame: &[u8]) -> Result<()> {
        let Ok((header, payload)) = ethernet::parse(frame) else {
            return Ok(());
        };
        // The firmware may use the card before the kernel does, from the card's own address.
        if from != Station::Host && !header.source.0.starts_with(&PREFIX) {
            return Ok(());
        }
        let mut state = self.state()?;
        if let Station::Machine(machine) = from
            && state.ports[machine].reach != Reach::Whole
        {
            return Ok(());
        }
        state.stations.insert(header.source.0, from);
        let known = state.stations.get(&header.destination.0).copied();
        let to =
            known.filter(|_| !(state.is_service_shared && header.destination == SERVICE_HARDWARE));
        let reached: Vec<usize> = (0..state.ports.len())
            .filter(|&index| {
                let station = Station::Machine(index);
                station != from && to.is_none_or(|to| to == station) && state.joins(from, index)
            })
            .collect();
        let reaches_host = from != Station::Host && to.is_none_or(|to| to == Station::Host);
        if reached.is_empty() && !reaches_host {
            return Ok(());
        }
        state.judge.observe(from, header, payload)?;
        if reaches_host {
            (&self.tap)
                .write_all(frame)
                .context("handing the host a frame")?;
        }
        for index in reached {
            match state.ports[index].socket.send(frame) {
                Ok(_) => {}
                Err(error) if is_absence(&error) => {}
                Err(error) => return Err(error).context("handing a machine a frame"),
            }
        }
        if state.judge.is_transferring()
            && state.strike.is_some_and(|strike| {
                strike.planned.point == Point::Transfer && strike.fallen_at.is_none()
            })
        {
            state.strike()?;
        }
        if state.strike.is_some_and(|strike| {
            strike.planned.end == End::Granted && strike.fallen_at.is_some() && !strike.has_ended
        }) && state.judge.newest_term() > state.strike.map(|strike| strike.term)
        {
            state.end_loss()?;
        }
        Ok(())
    }
}

impl State {
    fn joins(&self, from: Station, to: usize) -> bool {
        let is_cut = self.cut.is_some_and(|(one, other)| match from {
            Station::Machine(from) => (from, to) == (one, other) || (to, from) == (one, other),
            Station::Host => false,
        });
        self.ports[to].reach != Reach::Nobody && !is_cut
    }

    // The caller holds the hub, so no frame passes between the choice of the moment and the loss.
    fn strike(&mut self) -> Result<bool> {
        let Some(strike) = &mut self.strike else {
            bail!("no loss was ordered");
        };
        if strike.fallen_at.is_some() {
            return Ok(true);
        }
        // A term granted to a machine that dies before it learns of it has no successor.
        if self.judge.is_contested() {
            return Ok(false);
        }
        ensure!(
            self.judge.newest_term() == Some(strike.term),
            "the pair split and nothing was taken away"
        );
        strike.fallen_at = Some(Instant::now());
        let Strike {
            planned,
            primary,
            standby,
            process,
            ..
        } = *strike;
        self.is_service_shared = planned.is_service_shared;
        self.judge.holds_again(primary);
        match planned.loss {
            Loss::PrimaryKilled | Loss::PrimaryCutOff => self.ports[primary].reach = Reach::Nobody,
            Loss::StandbyKilled => self.ports[standby].reach = Reach::Nobody,
            Loss::LinkCut => self.cut = Some((primary, standby)),
            Loss::PrimaryStopped => self.ports[primary].reach = Reach::Mute,
            Loss::StandbyStopped => self.ports[standby].reach = Reach::Mute,
        }
        if let Some(process) = process {
            let name = if planned.loss.is_final() {
                "KILL"
            } else {
                "STOP"
            };
            signal(process, name)?;
        }
        Ok(true)
    }

    fn end_loss(&mut self) -> Result<()> {
        let strike = self.strike.as_mut().context("nothing was lost")?;
        strike.has_ended = true;
        let Strike {
            primary,
            standby,
            process,
            ..
        } = *strike;
        self.cut = None;
        for machine in [primary, standby] {
            self.ports[machine].reach = Reach::Whole;
        }
        self.judge.returns(primary);
        if let Some(process) = process {
            signal(process, "CONT")?;
        }
        Ok(())
    }
}

fn signal(process: u32, name: &str) -> Result<()> {
    let status = Command::new("sh")
        .args(["-c", &format!("kill -{name} {process}")])
        .status()
        .with_context(|| format!("sending {name}"))?;
    ensure!(status.success(), "no process {process} to send {name}");
    Ok(())
}

// No QEMU has the other end, so the frame is lost as at an unplugged cable.
#[expect(
    clippy::std_instead_of_core,
    reason = "core::io::ErrorKind is unstable"
)]
fn is_absence(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::ConnectionRefused
}
