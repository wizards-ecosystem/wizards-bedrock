use core::net::SocketAddrV4;

use crate::connection::{State, TIME_WAIT_NS};
use crate::interface::{Interface, Peer};
use crate::neighbor::{Resolution, Step};
use crate::storage::{self, Frame, Storage};
use crate::wire::arp::Operation;
use crate::wire::ethernet::MacAddress;
use crate::wire::icmp::{self, EchoKind};
use crate::wire::ipv4::{Ipv4Address, Protocol};
use crate::wire::{tcp, udp};

use super::{
    ABANDONED_LIFE_NS, DATAGRAM_SOCKETS, Discard, Echo, FIRST_LISTENER, FIRST_SOCKET, NEVER, Reply,
    SOURCES, Stack,
};

impl Stack {
    // Once `transmit` has answered `None`, this lies ahead of the time it was given.
    pub fn next_deadline(&self) -> Option<u64> {
        if !self.answers.is_empty() || !self.echoes.is_empty() {
            return Some(self.clock);
        }
        self.due
            .iter()
            .copied()
            .filter(|&due| due != NEVER)
            .chain(self.neighbors.next_deadline())
            .min()
    }

    // Writes one frame and returns its length. Call until it answers `None`.
    pub fn transmit(&mut self, now: u64, storage: &mut Storage, out: &mut Frame) -> Option<usize> {
        let interface = self.interface?;
        self.observe(now);
        let length = self.next_frame(interface, storage, out)?;
        self.counters.frames_sent += 1;
        Some(length)
    }

    fn next_frame(
        &mut self,
        interface: Interface,
        storage: &mut Storage,
        out: &mut Frame,
    ) -> Option<usize> {
        loop {
            let sent = if let Some((_, (peer, reply))) = self.answers.pop() {
                self.send_reply(interface, peer, reply, out)
            } else if let Some((slot, echo)) = self.echoes.pop() {
                let data = &storage::echo(storage, slot)[..echo.length];
                self.send_echo(interface, echo, data, out)
            } else if let Some(step) = self.neighbors.step(self.clock) {
                self.ask_neighbor(interface, step, out)
            } else {
                let source = self.next_due()?;
                self.cursor = (source + 1) % SOURCES;
                if let Some(index) = source.checked_sub(FIRST_LISTENER) {
                    self.serve_listener(interface, index, out)
                } else if let Some(index) = source.checked_sub(FIRST_SOCKET) {
                    self.serve_socket(interface, index, storage, out)
                } else {
                    self.serve_connection(interface, source, storage, out)
                }
            };
            if sent.is_some() {
                return sent;
            }
        }
    }

    // One frame a turn, so a busy source cannot keep the others waiting.
    fn next_due(&self) -> Option<usize> {
        (self.cursor..SOURCES)
            .chain(0..self.cursor)
            .find(|&source| self.due[source] <= self.clock)
    }

    // Strictly later than now, so that a pass over the sources always ends.
    fn wait(&mut self, source: usize, until: Option<u64>) {
        self.due[source] = until.map_or(NEVER, |until| until.max(self.clock.saturating_add(1)));
    }

    // Everything that may have waited for a neighbour looks again.
    pub(super) fn wake_senders(&mut self) {
        self.due[..FIRST_LISTENER].fill(0);
        for index in 0..DATAGRAM_SOCKETS {
            if let Some(socket) = self.sockets.at_mut(index) {
                socket.sending.reconsider();
            }
        }
    }

    // Drawn, because a plain count would tell each peer how much we send to the others.
    fn identification(&mut self) -> u16 {
        self.draw(SocketAddrV4::new(Ipv4Address::BROADCAST, 0)) as u16
    }

    fn resolve(&mut self, interface: Interface, address: Ipv4Address) -> Resolution {
        interface
            .next_hop(address)
            .map_or(Resolution::Unreachable, |next_hop| {
                self.neighbors.resolve(self.clock, next_hop)
            })
    }

    fn send_reply(
        &mut self,
        interface: Interface,
        peer: Peer,
        reply: Reply,
        out: &mut Frame,
    ) -> Option<usize> {
        match reply {
            Reply::Arp => interface.emit_arp(Operation::Reply, peer, out),
            Reply::Segment(header) => self.send_header(interface, peer, header, out),
            Reply::PortUnreachable(quote) => {
                let identification = self.identification();
                interface.emit_ipv4(identification, peer, Protocol::Icmp, out, |_, payload| {
                    icmp::emit_port_unreachable(&quote, payload).ok()
                })
            }
        }
    }

    fn send_header(
        &mut self,
        interface: Interface,
        peer: Peer,
        header: tcp::Header,
        out: &mut Frame,
    ) -> Option<usize> {
        let identification = self.identification();
        interface.emit_ipv4(
            identification,
            peer,
            Protocol::Tcp,
            out,
            |addresses, payload| tcp::emit(addresses, header, &[], payload).ok(),
        )
    }

    fn send_echo(
        &mut self,
        interface: Interface,
        echo: Echo,
        data: &[u8],
        out: &mut Frame,
    ) -> Option<usize> {
        let reply = icmp::Echo {
            kind: EchoKind::Reply,
            identifier: echo.identifier,
            sequence: echo.sequence,
        };
        self.counters.copied(data.len());
        let identification = self.identification();
        interface.emit_ipv4(
            identification,
            echo.peer,
            Protocol::Icmp,
            out,
            |_, payload| icmp::emit_echo(reply, data, payload).ok(),
        )
    }

    fn ask_neighbor(&mut self, interface: Interface, step: Step, out: &mut Frame) -> Option<usize> {
        match step {
            Step::Ask(address) => {
                let everyone = Peer {
                    hardware: MacAddress::BROADCAST,
                    address,
                };
                interface.emit_arp(Operation::Request, everyone, out)
            }
            Step::GaveUp => {
                self.wake_senders();
                None
            }
        }
    }

    fn serve_connection(
        &mut self,
        interface: Interface,
        index: usize,
        storage: &mut Storage,
        out: &mut Frame,
    ) -> Option<usize> {
        let Some(connection) = self.connections.at(index) else {
            self.wait(index, None);
            return None;
        };
        let address = *connection.remote().ip();
        let life = match connection.status().state {
            State::TimeWait => ABANDONED_LIFE_NS + TIME_WAIT_NS,
            _ => ABANDONED_LIFE_NS,
        };
        let expiry = self.abandoned_at[index].map(|at| at.saturating_add(life));
        if expiry.is_some_and(|at| at <= self.clock) {
            self.reset(index);
            return None;
        }
        let deadline = connection.next_deadline();
        if deadline.is_none_or(|at| at > self.clock) {
            self.wait(index, deadline.into_iter().chain(expiry).min());
            return None;
        }
        let expiring = connection.is_expiring(self.clock);
        let resolution = if expiring {
            Resolution::Unreachable
        } else {
            self.resolve(interface, address)
        };
        let hardware = match resolution {
            Resolution::Known(hardware) => Some(hardware),
            Resolution::Waiting => {
                self.wait(index, expiry);
                return None;
            }
            Resolution::Unreachable => None,
        };
        let identification = self.identification();
        let connection = self.connections.at_mut(index)?;
        let send = storage::connection(storage, index)?.send;
        while let Ok(Some(segment)) = connection.transmit(self.clock, send) {
            let Some(hardware) = hardware else {
                self.counters.discard(Discard::Unreachable);
                continue;
            };
            let [first, second] = segment.payload;
            self.counters.copied(first.len() + second.len());
            return interface.emit_ipv4(
                identification,
                Peer { hardware, address },
                Protocol::Tcp,
                out,
                |addresses, payload| {
                    tcp::emit(addresses, segment.header, &segment.payload, payload).ok()
                },
            );
        }
        let deadline = connection.next_deadline();
        self.wait(index, deadline.into_iter().chain(expiry).min());
        self.reap(index);
        None
    }

    fn serve_socket(
        &mut self,
        interface: Interface,
        index: usize,
        storage: &mut Storage,
        out: &mut Frame,
    ) -> Option<usize> {
        let next = self
            .sockets
            .at(index)
            .and_then(|socket| socket.sending.next());
        let Some((slot, datagram)) = next else {
            self.wait(FIRST_SOCKET + index, None);
            let done = self
                .sockets
                .at(index)
                .is_some_and(|socket| socket.unbound && socket.sending.is_empty());
            if done {
                self.sockets.remove(index);
            }
            return None;
        };
        let address = *datagram.remote.ip();
        let resolution = self.resolve(interface, address);
        let socket = self.sockets.at_mut(index)?;
        let hardware = match resolution {
            Resolution::Known(hardware) => Some(hardware),
            Resolution::Waiting => {
                socket.sending.wait(slot);
                return None;
            }
            Resolution::Unreachable => None,
        };
        socket.sending.remove(slot);
        let ports = udp::Header {
            source_port: socket.port,
            destination_port: datagram.remote.port(),
        };
        let Some(hardware) = hardware else {
            self.counters.discard(Discard::Unreachable);
            return None;
        };
        let data = &storage::sending(storage, index, slot)[..datagram.length];
        self.counters.copied(data.len());
        let identification = self.identification();
        interface.emit_ipv4(
            identification,
            Peer { hardware, address },
            Protocol::Udp,
            out,
            |addresses, payload| udp::emit(addresses, ports, data, payload).ok(),
        )
    }

    fn serve_listener(
        &mut self,
        interface: Interface,
        index: usize,
        out: &mut Frame,
    ) -> Option<usize> {
        let Some(listener) = self.listeners.at_mut(index) else {
            self.wait(FIRST_LISTENER + index, None);
            return None;
        };
        let Some(pending) = listener.next_answer(self.clock) else {
            let deadline = listener.next_deadline();
            self.wait(FIRST_LISTENER + index, deadline);
            return None;
        };
        let peer = Peer {
            hardware: pending.hardware,
            address: *pending.record.remote.ip(),
        };
        let answer = pending.record.answer(storage::RECEIVE_BYTES);
        self.send_header(interface, peer, answer, out)
    }
}
