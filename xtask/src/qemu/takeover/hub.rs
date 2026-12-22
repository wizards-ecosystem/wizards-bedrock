use core::net::Ipv4Addr;
use std::collections::HashMap;
use std::fs::File;
use std::io::{Read, Write};
use std::net::UdpSocket;
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Error, Result, anyhow, ensure};
use net_core::wire::ethernet;

use super::judge::{Judge, Station};
use super::{Draw, SERVICE_HARDWARE, watch};

// The namespace is this check's own, so nothing else takes these ports.
const FIRST_PORT: u16 = 7200;
const LONGEST_FRAME: usize = 2048;

// A machine's own address is this prefix and two bytes of its identity, the first not zero.
const PREFIX: [u8; 4] = [0x02, 0x42, 0x54, 0x4b];

// Joins the machines and the host's TAP interface, and shows the judge each frame before anybody
// receives it.
pub(super) struct Hub {
    tap: File,
    state: Mutex<State>,
    faults: Sender<Error>,
}

struct State {
    machines: Vec<UdpSocket>,
    stations: HashMap<[u8; 6], Station>,
    // Whether frames for the service go to every machine or only where a switch would send them.
    is_service_shared: bool,
    judge: Judge,
}

impl Hub {
    pub(super) fn open(tap: File, draw: &mut Draw, faults: Sender<Error>) -> Result<Arc<Self>> {
        let is_service_shared = draw.below(2) == 0;
        println!(
            "[xtask] takeover: frames for the service go to {}",
            if is_service_shared {
                "every machine"
            } else {
                "the machine that last sent from its address"
            }
        );
        let mut reader = tap.try_clone().context("sharing the TAP interface")?;
        let hub = Arc::new(Self {
            tap,
            state: Mutex::new(State {
                machines: Vec::new(),
                stations: HashMap::new(),
                is_service_shared,
                judge: Judge::default(),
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

    // Opens a port for one more machine and gives the network backend that reaches it.
    pub(super) fn attach(self: &Arc<Self>) -> Result<String> {
        let mut state = self.state()?;
        let index = state.machines.len();
        let here = FIRST_PORT + 2 * index as u16;
        let there = here + 1;
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, here)).context("binding a hub port")?;
        socket
            .connect((Ipv4Addr::LOCALHOST, there))
            .context("connecting a hub port")?;
        state
            .machines
            .push(socket.try_clone().context("sharing a hub port")?);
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

    // The machine with the newest term.
    pub(super) fn holder(&self) -> Result<Option<usize>> {
        Ok(self.state()?.judge.holder())
    }

    pub(super) fn newest_term(&self) -> Result<Option<u64>> {
        Ok(self.state()?.judge.newest_term())
    }

    pub(super) fn term_of(&self, machine: usize) -> Result<Option<u64>> {
        Ok(self.state()?.judge.term_of(machine))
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
        state.judge.observe(from, header, payload)?;
        state.stations.insert(header.source.0, from);
        let known = state.stations.get(&header.destination.0).copied();
        let to =
            known.filter(|_| !(state.is_service_shared && header.destination == SERVICE_HARDWARE));
        if from != Station::Host && to.is_none_or(|to| to == Station::Host) {
            (&self.tap)
                .write_all(frame)
                .context("handing the host a frame")?;
        }
        for (index, machine) in state.machines.iter().enumerate() {
            let station = Station::Machine(index);
            if station != from && to.is_none_or(|to| to == station) {
                match machine.send(frame) {
                    Ok(_) => {}
                    Err(error) if is_absence(&error) => {}
                    Err(error) => return Err(error).context("handing a machine a frame"),
                }
            }
        }
        Ok(())
    }
}

// No QEMU has the other end, so the frame is lost as at an unplugged cable.
#[expect(
    clippy::std_instead_of_core,
    reason = "core::io::ErrorKind is unstable"
)]
fn is_absence(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::ConnectionRefused
}
