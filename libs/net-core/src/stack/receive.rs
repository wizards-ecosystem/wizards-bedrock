use core::net::SocketAddrV4;

use crate::connection::{self, Connection, HalfOpen, State};
use crate::datagram::Datagram;
use crate::interface::{Interface, Peer};
use crate::listener::Pending;
use crate::sequence::SequenceNumber;
use crate::storage::{self, CAPACITY, DATAGRAM_BYTES, Storage};
use crate::wire::arp::{self, Operation};
use crate::wire::ethernet::{self, EtherType, MacAddress};
use crate::wire::icmp::{self, EchoKind, Message, Quote};
use crate::wire::ipv4::{self, Protocol};
use crate::wire::tcp::{self, Flags};
use crate::wire::udp;

use super::{Discard, Echo, FIRST_LISTENER, Reply, Stack};

// The least each limit admits in one second. It admits less than twice this.
const REFUSALS: u64 = 64;
const ECHO_REPLIES: u64 = 64;

const PROTOCOL_UNREACHABLE: u8 = 2;
const PORT_UNREACHABLE: u8 = 3;

impl Stack {
    // Whatever the frame calls for waits in the stack until `transmit`.
    pub fn receive(&mut self, now: u64, frame: &[u8], storage: &mut Storage) {
        self.observe(now);
        self.counters.frames_received += 1;
        if let Err(cause) = self.process(frame, storage) {
            self.counters.discard(cause);
        }
    }

    fn process(&mut self, frame: &[u8], storage: &mut Storage) -> Result<(), Discard> {
        let interface = self.interface.ok_or(Discard::NotStarted)?;
        let (link, packet) = ethernet::parse(frame).map_err(|error| match error {
            ethernet::Error::UnsupportedType(_) => Discard::Unsupported,
            _ => Discard::Malformed,
        })?;
        let ours = link.destination == interface.hardware;
        if !ours && link.destination != MacAddress::BROADCAST {
            return Err(Discard::Stray);
        }
        if link.source.is_multicast() {
            return Err(Discard::Source);
        }
        match link.ether_type {
            EtherType::Arp => self.process_arp(interface, packet),
            EtherType::Ipv4 if ours => self.process_ipv4(interface, link.source, packet, storage),
            EtherType::Ipv4 => Err(Discard::NotOurs),
        }
    }

    fn process_arp(&mut self, interface: Interface, packet: &[u8]) -> Result<(), Discard> {
        let packet = arp::parse(packet).map_err(|_| Discard::Malformed)?;
        if packet.target_protocol != interface.address {
            return Err(Discard::NotOurs);
        }
        let peer = Peer {
            hardware: packet.sender_hardware,
            address: packet.sender_protocol,
        };
        let neighbor = interface.is_local(peer.address) && interface.is_host(peer.address);
        // A host about to take an address asks for it without a source of its own.
        let probe = packet.operation == Operation::Request && peer.address.is_unspecified();
        if peer.hardware.is_multicast() || !neighbor && !probe {
            return Err(Discard::Source);
        }
        match packet.operation {
            Operation::Request => {
                if neighbor {
                    self.neighbors.hear(self.clock, peer.address, peer.hardware);
                }
                self.reply(peer, Reply::Arp);
            }
            Operation::Reply => {
                if !self
                    .neighbors
                    .answer(self.clock, peer.address, peer.hardware)
                {
                    return Err(Discard::Unsolicited);
                }
                self.wake_senders();
            }
        }
        Ok(())
    }

    fn process_ipv4(
        &mut self,
        interface: Interface,
        hardware: MacAddress,
        packet: &[u8],
        storage: &mut Storage,
    ) -> Result<(), Discard> {
        let (addresses, payload) = ipv4::parse(packet).map_err(|error| match error {
            ipv4::Error::Fragment => Discard::Fragment,
            ipv4::Error::Source => Discard::Source,
            ipv4::Error::UnsupportedProtocol(_) => Discard::Unsupported,
            _ => Discard::Malformed,
        })?;
        if addresses.destination != interface.address {
            return Err(Discard::NotOurs);
        }
        if !interface.is_host(addresses.source) {
            return Err(Discard::Source);
        }
        let peer = Peer {
            hardware,
            address: addresses.source,
        };
        match addresses.protocol {
            Protocol::Icmp => self.process_icmp(interface, peer, payload, storage),
            Protocol::Tcp => {
                let (header, text) =
                    tcp::parse(addresses, payload).map_err(|_| Discard::Malformed)?;
                self.process_segment(interface, peer, &header, text, storage)
            }
            Protocol::Udp => {
                let (ports, data) =
                    udp::parse(addresses, payload).map_err(|_| Discard::Malformed)?;
                self.process_datagram(peer, ports, data, packet, storage)
            }
        }
    }

    fn process_icmp(
        &mut self,
        interface: Interface,
        peer: Peer,
        message: &[u8],
        storage: &mut Storage,
    ) -> Result<(), Discard> {
        let message = icmp::parse(message).map_err(|error| match error {
            icmp::Error::UnsupportedType(_) => Discard::Unsupported,
            _ => Discard::Malformed,
        })?;
        match message {
            Message::Echo(echo, data) if echo.kind == EchoKind::Request => {
                self.process_echo(peer, echo, data, storage)
            }
            Message::Echo(..) => Err(Discard::Unsolicited),
            Message::DestinationUnreachable { code, quote } => {
                let index = self.find_quoted(interface, quote)?;
                if matches!(code, PROTOCOL_UNREACHABLE | PORT_UNREACHABLE)
                    && let Some(connection) = self.connections.at_mut(index)
                {
                    connection.refuse_opening();
                    self.reap(index);
                }
                Ok(())
            }
            Message::TimeExceeded { quote, .. } => self.find_quoted(interface, quote).map(drop),
        }
    }

    fn process_echo(
        &mut self,
        peer: Peer,
        request: icmp::Echo,
        data: &[u8],
        storage: &mut Storage,
    ) -> Result<(), Discard> {
        let length = data.len();
        if length > DATAGRAM_BYTES {
            return Err(Discard::Malformed);
        }
        if !self
            .echo_replies
            .admit(self.clock, &self.keys, ECHO_REPLIES)
        {
            return Err(Discard::RateLimited);
        }
        let echo = Echo {
            peer,
            identifier: request.identifier,
            sequence: request.sequence,
            length,
        };
        let slot = self.echoes.push(echo).ok_or(Discard::QueueFull)?;
        storage::echo(storage, slot)[..length].copy_from_slice(data);
        self.counters.copied(length);
        Ok(())
    }

    // An error counts only when it quotes a segment that a connection still waits on.
    fn find_quoted(&self, interface: Interface, quote: Quote) -> Result<usize, Discard> {
        if quote.header.protocol != Protocol::Tcp || quote.header.source != interface.address {
            return Err(Discard::Unsolicited);
        }
        let remote = SocketAddrV4::new(quote.header.destination, quote.destination_port());
        let sequence = SequenceNumber(quote.tcp_sequence());
        self.find_connection(quote.source_port(), remote)
            .filter(|&index| {
                self.connections
                    .at(index)
                    .is_some_and(|connection| connection.is_outstanding(sequence))
            })
            .ok_or(Discard::Unsolicited)
    }

    fn process_datagram(
        &mut self,
        peer: Peer,
        ports: udp::Header,
        data: &[u8],
        packet: &[u8],
        storage: &mut Storage,
    ) -> Result<(), Discard> {
        let length = data.len();
        if length > DATAGRAM_BYTES {
            return Err(Discard::Malformed);
        }
        let bound = self
            .sockets
            .position(|socket| socket.port == ports.destination_port && !socket.unbound);
        let Some(index) = bound else {
            return Err(self.refuse_datagram(peer, packet));
        };
        let socket = self.sockets.at_mut(index).ok_or(Discard::NoSocket)?;
        let remote = SocketAddrV4::new(peer.address, ports.source_port);
        let slot = socket
            .received
            .push(Datagram { remote, length })
            .ok_or(Discard::QueueFull)?;
        storage::received(storage, index, slot)[..length].copy_from_slice(data);
        self.counters.copied(length);
        Ok(())
    }

    fn refuse_datagram(&mut self, peer: Peer, packet: &[u8]) -> Discard {
        // A header with options would need a longer quote, so its sender hears nothing.
        let plain = ipv4::header_length(packet) == Ok(ipv4::HEADER_BYTES);
        let Some(quote) = packet.first_chunk().filter(|_| plain) else {
            return Discard::NoSocket;
        };
        if !self.refusals.admit(self.clock, &self.keys, REFUSALS) {
            return Discard::RateLimited;
        }
        self.reply(peer, Reply::PortUnreachable(*quote));
        Discard::NoSocket
    }

    fn process_segment(
        &mut self,
        interface: Interface,
        peer: Peer,
        header: &tcp::Header,
        text: &[u8],
        storage: &mut Storage,
    ) -> Result<(), Discard> {
        let remote = SocketAddrV4::new(peer.address, header.source_port);
        if let Some(index) = self.find_connection(header.destination_port, remote) {
            self.give(index, peer, header, text, storage);
            return Ok(());
        }
        let listening = self
            .listeners
            .position(|listener| listener.port == header.destination_port);
        let Some(index) = listening else {
            return Err(self.refuse_segment(peer, header, text));
        };
        let listener = self.listeners.at_mut(index).ok_or(Discard::NoSocket)?;
        let opening = header.flags.contains(Flags::SYN);
        if let Some(record) = listener.find(remote) {
            if header.flags.contains(Flags::RST) {
                if header.sequence == record.initial_receive.advance(1).0 {
                    listener.forget(remote);
                }
                return Ok(());
            }
            // A peer that began again resets the old attempt when it sees the old answer.
            if opening {
                listener.answer_again(self.clock, remote);
                self.due[FIRST_LISTENER + index] = 0;
                return Ok(());
            }
            if header.flags.contains(Flags::ACK)
                && header.acknowledgment == record.initial_send.advance(1).0
            {
                return self.establish(index, &record, peer, header, text, storage);
            }
            return Err(self.refuse_segment(peer, header, text));
        }
        if !opening || header.flags.contains(Flags::ACK) || header.flags.contains(Flags::RST) {
            return Err(self.refuse_segment(peer, header, text));
        }
        // An answer now would promise a place there may not be. The peer sends its SYN again.
        if listener.accepted.is_full() {
            return Err(Discard::BacklogFull);
        }
        if !self.has_place() {
            return Err(Discard::ConnectionsFull);
        }
        let local = SocketAddrV4::new(interface.address, header.destination_port);
        let record = HalfOpen {
            local,
            remote,
            initial_send: self.keys.generate(self.clock, local, remote),
            initial_receive: SequenceNumber(header.sequence),
            maximum_segment_size: header.maximum_segment_size,
            window_scale: header.window_scale,
            answered_at: self.clock,
            retries: 0,
        };
        if let Some(listener) = self.listeners.at_mut(index) {
            listener.admit(Pending::new(record, peer.hardware));
        }
        self.due[FIRST_LISTENER + index] = 0;
        Ok(())
    }

    // With no place the record stays, so the peer's next segment tries again.
    fn establish(
        &mut self,
        listener: usize,
        record: &HalfOpen,
        peer: Peer,
        header: &tcp::Header,
        text: &[u8],
        storage: &mut Storage,
    ) -> Result<(), Discard> {
        let full = self
            .listeners
            .at(listener)
            .is_none_or(|listener| listener.accepted.is_full());
        if full {
            return Err(Discard::BacklogFull);
        }
        if !self.make_room() {
            return Err(Discard::ConnectionsFull);
        }
        let connection = self
            .insert(Connection::accept(record, CAPACITY))
            .ok_or(Discard::ConnectionsFull)?;
        let index = connection.index();
        self.give(index, peer, header, text, storage);
        let opened = self
            .connections
            .at(index)
            .is_some_and(|connection| connection.status().state != State::SynReceived);
        if !opened {
            self.release(index);
            return Err(Discard::NoSocket);
        }
        if let Some(listener) = self.listeners.at_mut(listener) {
            listener.forget(record.remote);
            listener.accepted.push(connection);
        }
        Ok(())
    }

    fn give(
        &mut self,
        index: usize,
        peer: Peer,
        header: &tcp::Header,
        text: &[u8],
        storage: &mut Storage,
    ) {
        let (Some(connection), Some(buffers)) = (
            self.connections.at_mut(index),
            storage::connection(storage, index),
        ) else {
            return;
        };
        self.due[index] = 0;
        self.counters.copied(text.len());
        let answer = connection.receive(self.clock, header, text, buffers.receive);
        if self.abandoned_at[index].is_some() && connection.status().readable > 0 {
            self.reset(index);
            return;
        }
        if let Ok(Some(answer)) = answer {
            self.reply(peer, Reply::Segment(answer));
        }
        self.reap(index);
    }

    fn refuse_segment(&mut self, peer: Peer, header: &tcp::Header, text: &[u8]) -> Discard {
        let Some(reset) = connection::refuse(header, text.len()) else {
            return Discard::NoSocket;
        };
        if !self.refusals.admit(self.clock, &self.keys, REFUSALS) {
            return Discard::RateLimited;
        }
        self.reply(peer, Reply::Segment(reset));
        Discard::NoSocket
    }
}
