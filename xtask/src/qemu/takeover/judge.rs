use core::net::{Ipv4Addr, SocketAddrV4};
use core::time::Duration;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::Instant;

use ::takeover::wire::{Fault, Message};
use ::takeover::{Ask, Grant, Identity};
use anyhow::{Context, Result, bail, ensure};
use net_core::sequence::SequenceNumber;
use net_core::wire::ethernet::{self, EtherType};
use net_core::wire::ipv4::{self, Protocol};
use net_core::wire::tcp::{self, Flags};
use net_core::wire::{arp, udp};

use super::link::Flows;
use super::{ARBITER_PORT, LINK_PORT, SERVICE, SERVICE_HARDWARE, SERVICE_PORT};

// Within this time of reaching the others again, the holder of an older term has learned of the new
// one and is silent for the service.
const LAST_WORD: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Station {
    Host,
    Machine(usize),
}

// What a sequence number of the service's stream stands for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Symbol {
    Start,
    Byte(u8),
    End,
}

struct Stream {
    client_port: u16,
    first: SequenceNumber,
    // One past the highest sequence number of the client that was carried to a machine.
    carried: SequenceNumber,
    // The highest that any machine has acknowledged to the client.
    acknowledged: Option<SequenceNumber>,
    has_client_ended: bool,
    start: Option<SequenceNumber>,
    // By distance from `start`.
    sent: Vec<Option<Symbol>>,
}

// What one machine has of another's log.
#[derive(Default)]
struct Copied {
    // Ends of the log's parts that were carried to it, each with what the client had sent by then.
    // The log holds nothing that came later before that end.
    offered: VecDeque<(u64, SequenceNumber)>,
    // What the client had sent when the last position it acknowledged was carried to it.
    held: Option<SequenceNumber>,
}

// Tells a right takeover from a wrong one by the frames alone.
#[derive(Default)]
pub(super) struct Judge {
    identities: HashMap<[u8; 16], usize>,
    grants: BTreeMap<u64, Identity>,
    // The newest term any machine has asked for.
    asked: u64,
    addresses: HashMap<Ipv4Addr, usize>,
    flows: Flows,
    // By primary and standby.
    copies: HashMap<(usize, usize), Copied>,
    // By primary: the term it paired in and the standby.
    pairs: HashMap<usize, (u64, usize)>,
    is_transferring: bool,
    // The newest term whose holder has sent from the service's address.
    spoken: u64,
    // What a machine may still acknowledge once the holder of a later term has spoken. It is none
    // when no client had sent anything by then.
    fences: HashMap<usize, Option<SequenceNumber>>,
    // When a machine that was lost could reach the others again.
    returned: HashMap<usize, Instant>,
    stream: Option<Stream>,
}

impl Judge {
    pub(super) fn observe(
        &mut self,
        from: Station,
        header: ethernet::Header,
        payload: &[u8],
    ) -> Result<()> {
        let source = match header.ether_type {
            EtherType::Arp => arp::parse(payload)
                .ok()
                .map(|packet| packet.sender_protocol),
            EtherType::Ipv4 => ipv4::parse(payload).ok().map(|(packet, _)| packet.source),
        };
        let packet = (header.ether_type == EtherType::Ipv4)
            .then(|| ipv4::parse(payload).ok())
            .flatten();
        match from {
            Station::Host => match packet {
                Some((addresses, segment)) if addresses.destination == SERVICE => {
                    self.asked(addresses, segment)
                }
                Some((addresses, datagram)) => self.granted(addresses, datagram),
                None => Ok(()),
            },
            Station::Machine(machine) => {
                let is_service = header.source == SERVICE_HARDWARE;
                ensure!(
                    is_service == (source == Some(SERVICE)),
                    "machine {} sent a frame from {:02x?} with the source {source:?}",
                    machine + 1,
                    header.source.0
                );
                if is_service {
                    self.answered(machine, packet)
                } else {
                    let Some((addresses, body)) = packet else {
                        return Ok(());
                    };
                    self.addresses.insert(addresses.source, machine);
                    match addresses.protocol {
                        Protocol::Udp => self.requested(machine, addresses, body),
                        Protocol::Tcp => self.linked(machine, addresses, body),
                        Protocol::Icmp => Ok(()),
                    }
                }
            }
        }
    }

    pub(super) fn holder(&self) -> Option<usize> {
        let (_, identity) = self.grants.last_key_value()?;
        self.identities.get(&identity.0).copied()
    }

    pub(super) fn newest_term(&self) -> Option<u64> {
        self.grants.last_key_value().map(|(&term, _)| term)
    }

    // Whether a machine has asked for a term that nobody was seen to be granted.
    pub(super) fn is_contested(&self) -> bool {
        self.newest_term().is_none_or(|newest| newest < self.asked)
    }

    // The newest term whose holder has sent from the service's address.
    pub(super) const fn spoken(&self) -> u64 {
        self.spoken
    }

    // Whether the last message between machines was a part of a later snapshot with more to come.
    pub(super) const fn is_transferring(&self) -> bool {
        self.is_transferring
    }

    // How many bytes of the client were carried to a machine and how many of the service to it.
    pub(super) fn exchanged(&self) -> (u32, usize) {
        self.stream.as_ref().map_or((0, 0), |stream| {
            let asked = stream.carried.count_since(stream.first.advance(1));
            (asked, stream.sent.len().saturating_sub(1))
        })
    }

    pub(super) fn returns(&mut self, machine: usize) {
        self.returned.insert(machine, Instant::now());
    }

    // The newest term the machine was granted.
    pub(super) fn term_of(&self, machine: usize) -> Option<u64> {
        self.grants
            .iter()
            .rev()
            .find(|(_, identity)| self.identities.get(&identity.0) == Some(&machine))
            .map(|(&term, _)| term)
    }

    fn requested(
        &mut self,
        machine: usize,
        addresses: ipv4::Header,
        datagram: &[u8],
    ) -> Result<()> {
        let (ports, bytes) = udp::parse(addresses, datagram).context("reading a datagram")?;
        if ports.destination_port != ARBITER_PORT {
            return Ok(());
        }
        let Ask { asker, term } = Ask::decode(bytes).context("reading a request for a term")?;
        self.asked = self.asked.max(term);
        let owner = *self.identities.entry(asker.0).or_insert(machine);
        ensure!(
            owner == machine,
            "machines {} and {} use one identity",
            owner + 1,
            machine + 1
        );
        Ok(())
    }

    fn linked(&mut self, machine: usize, addresses: ipv4::Header, segment: &[u8]) -> Result<()> {
        let (header, text) = tcp::parse(addresses, segment)
            .with_context(|| format!("reading what machine {} sent another", machine + 1))?;
        if header.source_port != LINK_PORT && header.destination_port != LINK_PORT {
            return Ok(());
        }
        let Some(&other) = self.addresses.get(&addresses.destination) else {
            return Ok(());
        };
        let way = (
            SocketAddrV4::new(addresses.source, header.source_port),
            SocketAddrV4::new(addresses.destination, header.destination_port),
        );
        let Some(waiting) = self.flows.take(way, &header, text) else {
            return Ok(());
        };
        let bytes = core::mem::take(waiting);
        let mut rest = &bytes[..];
        loop {
            match Message::prefix(rest) {
                Ok((message, after)) => {
                    self.told(machine, other, message)?;
                    rest = after;
                }
                Err(Fault::Short) => break,
                Err(fault) => {
                    return Err(fault).with_context(|| {
                        format!("reading what machine {} sent another", machine + 1)
                    });
                }
            }
        }
        if let Some(waiting) = self.flows.take(way, &header, &[]) {
            *waiting = rest.to_vec();
        }
        Ok(())
    }

    fn told(&mut self, from: usize, to: usize, message: Message<'_>) -> Result<()> {
        self.is_transferring = false;
        match message {
            Message::Hello(_) => {
                self.copies.insert((to, from), Copied::default());
            }
            Message::Log {
                position, bytes, ..
            } => {
                let end = position + bytes.0.len() as u64;
                let copied = self.copies.entry((from, to)).or_default();
                if let Some(stream) = &self.stream
                    && copied.offered.back().is_none_or(|(last, _)| *last < end)
                {
                    copied.offered.push_back((end, stream.carried));
                }
            }
            Message::Acknowledgement(message) => {
                let copied = self.copies.entry((to, from)).or_default();
                while let Some(&(end, carried)) = copied.offered.front() {
                    copied.held = Some(carried);
                    if end >= message.held {
                        break;
                    }
                    copied.offered.pop_front();
                }
            }
            Message::Pairing(pairing) => {
                self.pairs.insert(from, (pairing.term, to));
            }
            Message::Snapshot(part) => {
                let end = part.offset + part.bytes.0.len() as u64;
                self.is_transferring = part.base.is_some() && end < part.total;
            }
            Message::Alive(_) | Message::Digest { .. } => {}
        }
        Ok(())
    }

    fn granted(&mut self, addresses: ipv4::Header, datagram: &[u8]) -> Result<()> {
        if addresses.protocol != Protocol::Udp {
            return Ok(());
        }
        let (ports, bytes) = udp::parse(addresses, datagram).context("reading a datagram")?;
        if ports.source_port != ARBITER_PORT {
            return Ok(());
        }
        let Grant { term, holder } = Grant::decode(bytes).context("reading a grant")?;
        ensure!(
            *self.grants.entry(term).or_insert(holder) == holder,
            "term {term} was granted twice"
        );
        Ok(())
    }

    fn asked(&mut self, addresses: ipv4::Header, segment: &[u8]) -> Result<()> {
        if addresses.protocol != Protocol::Tcp {
            return Ok(());
        }
        let (header, text) = tcp::parse(addresses, segment).context("reading the client")?;
        let next = SequenceNumber(header.sequence).advance(length(&header, text)?);
        let stream = self.stream.get_or_insert(Stream {
            client_port: header.source_port,
            first: SequenceNumber(header.sequence),
            carried: next,
            acknowledged: None,
            has_client_ended: false,
            start: None,
            sent: Vec::new(),
        });
        ensure!(
            stream.client_port == header.source_port,
            "the client opened a second connection"
        );
        stream.has_client_ended |= header.flags.contains(Flags::FIN);
        if stream.carried.is_before(next) {
            stream.carried = next;
        }
        Ok(())
    }

    fn answered(&mut self, machine: usize, packet: Option<(ipv4::Header, &[u8])>) -> Result<()> {
        let name = machine + 1;
        let term = self.term_of(machine).with_context(|| {
            format!("machine {name} answered for the service and never held a term")
        })?;
        if term > self.spoken {
            self.spoken = term;
            let carried = self.stream.as_ref().map(|stream| stream.carried);
            for &other in self.identities.values().filter(|&&other| other != machine) {
                self.fences.insert(other, carried);
            }
            self.fences.remove(&machine);
        }
        ensure!(
            term == self.spoken
                || self
                    .returned
                    .get(&machine)
                    .is_none_or(|since| since.elapsed() < LAST_WORD),
            "machine {name} still speaks for the service {} seconds after it could learn of term {}",
            LAST_WORD.as_secs(),
            self.spoken
        );
        let Some((addresses, segment)) = packet.filter(|(it, _)| it.protocol == Protocol::Tcp)
        else {
            return Ok(());
        };
        let (header, text) = tcp::parse(addresses, segment)
            .with_context(|| format!("reading what machine {name} sent for the service"))?;
        let fence = self.fences.get(&machine).copied();
        let copied = self
            .pairs
            .get(&machine)
            .filter(|(paired, _)| *paired == term)
            .map(|&(_, standby)| {
                let copied = self.copies.get(&(machine, standby));
                copied.and_then(|copied| copied.held)
            });
        let stream = self
            .stream
            .as_mut()
            .filter(|stream| {
                header.source_port == SERVICE_PORT && header.destination_port == stream.client_port
            })
            .with_context(|| format!("machine {name} answered a connection nobody opened"))?;
        if let Some(carried) = fence
            && header.flags.contains(Flags::ACK)
        {
            let acknowledged = SequenceNumber(header.acknowledgment);
            ensure!(
                carried.is_some_and(|carried| acknowledged.is_at_or_before(carried)),
                "machine {name} acknowledged {} after the holder of term {} had spoken, when only \
                 {carried:?} had been carried",
                header.acknowledgment,
                self.spoken
            );
        }
        ensure!(
            stream.has_client_ended || !header.flags.contains(Flags::RST),
            "machine {name} reset the client's connection"
        );
        if header.flags.contains(Flags::ACK) {
            let acknowledged = SequenceNumber(header.acknowledgment);
            if let Some(held) = copied {
                ensure!(
                    held.is_some_and(|held| acknowledged.is_at_or_before(held)),
                    "machine {name} did not wait for its standby: it acknowledged {} when the \
                     standby had confirmed no more than {held:?}",
                    header.acknowledgment
                );
            }
            let known = stream.acknowledged.get_or_insert(acknowledged);
            if known.is_before(acknowledged) {
                *known = acknowledged;
            }
            ensure!(
                term < self.spoken
                    || header.flags.contains(Flags::SYN)
                    || !acknowledged.is_before(*known),
                "machine {name} answers without input that was acknowledged: it is at {}, the \
                 client was told {}",
                header.acknowledgment,
                known.0
            );
        }
        stream
            .send(&header, text)
            .with_context(|| format!("comparing what machine {name} sent for the service"))
    }
}

impl Stream {
    fn send(&mut self, header: &tcp::Header, text: &[u8]) -> Result<()> {
        let is_start = header.flags.contains(Flags::SYN);
        let sequence = SequenceNumber(header.sequence);
        if is_start {
            let start = *self.start.get_or_insert(sequence);
            ensure!(
                start == sequence,
                "the stream starts at {} and at {}",
                start.0,
                sequence.0
            );
        }
        let symbols = is_start
            .then_some(Symbol::Start)
            .into_iter()
            .chain(text.iter().copied().map(Symbol::Byte))
            .chain(header.flags.contains(Flags::FIN).then_some(Symbol::End));
        if length(header, text)? == 0 {
            return Ok(());
        }
        let Some(start) = self.start else {
            bail!("the stream went on before it had started");
        };
        let first = usize::try_from(sequence.distance_from(start))
            .context("placing a segment before the start of the stream")?;
        for (offset, symbol) in (first..).zip(symbols) {
            if offset >= self.sent.len() {
                self.sent.resize(offset + 1, None);
            }
            let known = *self.sent[offset].get_or_insert(symbol);
            ensure!(
                known == symbol,
                "sequence number {offset} of the stream is {known:?} and {symbol:?}"
            );
        }
        Ok(())
    }
}

// In sequence numbers.
fn length(header: &tcp::Header, text: &[u8]) -> Result<u32> {
    let flags = [Flags::SYN, Flags::FIN].map(|flag| u32::from(header.flags.contains(flag)));
    Ok(u32::try_from(text.len()).context("measuring a segment")? + flags[0] + flags[1])
}

#[cfg(test)]
mod tests {
    use ::takeover::wire::Secret;
    use ::takeover::{Acknowledgement, Pairing};
    use net_core::wire::ethernet::MacAddress;
    use net_core::wire::ipv4::Ipv4Address;

    use super::super::HOST;
    use super::*;

    const CLIENT_PORT: u16 = 40000;
    const CLIENT_START: u32 = u32::MAX - 5;
    const SERVER_START: u32 = 900;

    const fn own(machine: usize) -> Ipv4Address {
        Ipv4Address::new(10, 77, 1, machine as u8)
    }

    fn show(judge: &mut Judge, from: Station, packet: ipv4::Header, body: &[u8]) -> Result<()> {
        let mut bytes = [0; 256];
        let head = ipv4::emit(packet, 0, body.len(), &mut bytes)?;
        bytes[head..head + body.len()].copy_from_slice(body);
        let hardware = if packet.source == SERVICE {
            SERVICE_HARDWARE
        } else {
            MacAddress([0x02, 0x42, 0x54, 0x4b, 1, 1])
        };
        let header = ethernet::Header {
            destination: MacAddress::BROADCAST,
            source: hardware,
            ether_type: EtherType::Ipv4,
        };
        judge.observe(from, header, &bytes[..head + body.len()])
    }

    fn datagram(
        judge: &mut Judge,
        from: Station,
        (source, destination): (Ipv4Address, Ipv4Address),
        (source_port, destination_port): (u16, u16),
        bytes: &[u8],
    ) -> Result<()> {
        let addresses = ipv4::Header {
            source,
            destination,
            protocol: Protocol::Udp,
        };
        let header = udp::Header {
            source_port,
            destination_port,
        };
        let mut body = [0; 64];
        let length = udp::emit(addresses, header, bytes, &mut body)?;
        show(judge, from, addresses, &body[..length])
    }

    fn ask(judge: &mut Judge, machine: usize, term: u64) -> Result<()> {
        let asker = Identity([machine as u8 + 1; 16]);
        let bytes = Ask { term, asker }.encode();
        let (from, way) = (Station::Machine(machine), (own(machine), HOST));
        datagram(judge, from, way, (9, ARBITER_PORT), &bytes)
    }

    fn grant(judge: &mut Judge, machine: usize, term: u64) -> Result<()> {
        ask(judge, machine, term)?;
        let holder = Identity([machine as u8 + 1; 16]);
        let bytes = Grant { term, holder }.encode();
        let way = (HOST, own(machine));
        datagram(judge, Station::Host, way, (ARBITER_PORT, 9), &bytes)
    }

    fn transmit(
        judge: &mut Judge,
        from: Station,
        (source, destination): (SocketAddrV4, SocketAddrV4),
        flags: Flags,
        (sequence, acknowledgment): (u32, u32),
        text: &[u8],
    ) -> Result<()> {
        let header = tcp::Header {
            source_port: source.port(),
            destination_port: destination.port(),
            sequence,
            acknowledgment,
            flags,
            window: 1000,
            urgent_pointer: 0,
            maximum_segment_size: None,
            window_scale: None,
        };
        let addresses = ipv4::Header {
            source: *source.ip(),
            destination: *destination.ip(),
            protocol: Protocol::Tcp,
        };
        let mut body = [0; 128];
        let length = tcp::emit(addresses, header, &[text], &mut body)?;
        show(judge, from, addresses, &body[..length])
    }

    fn segment(
        judge: &mut Judge,
        from: Station,
        flags: Flags,
        sequence: u32,
        acknowledged: u32,
        text: &[u8],
    ) -> Result<()> {
        let client = SocketAddrV4::new(HOST, CLIENT_PORT);
        let service = SocketAddrV4::new(SERVICE, SERVICE_PORT);
        let way = match from {
            Station::Host => (client, service),
            Station::Machine(_) => (service, client),
        };
        transmit(judge, from, way, flags, (sequence, acknowledged), text)
    }

    // Between machine 0, which holds term 1, and machine 1, which joined it.
    fn link(
        judge: &mut Judge,
        from: usize,
        sequence: &mut u32,
        message: Message<'_>,
    ) -> Result<()> {
        let ends = [
            SocketAddrV4::new(own(0), LINK_PORT),
            SocketAddrV4::new(own(1), 9),
        ];
        let (from, way) = (Station::Machine(from), (ends[from], ends[1 - from]));
        if *sequence == 0 {
            transmit(judge, from, way, Flags::SYN, (0, 0), &[])?;
            *sequence = 1;
        }
        let mut bytes = [0; 128];
        let length = message.encode(&mut bytes).context("encoding a message")?;
        transmit(
            judge,
            from,
            way,
            Flags::ACK,
            (*sequence, 0),
            &bytes[..length],
        )?;
        *sequence += length as u32;
        Ok(())
    }

    // A client sent 10 bytes to the holder of term 1 and got two answers; the holder of term 2 then
    // spoke, and the client sent 10 more.
    fn taken_over() -> Result<Judge> {
        let mut judge = Judge::default();
        let (old, new) = (Station::Machine(0), Station::Machine(1));
        let client = CLIENT_START.wrapping_add(1);
        grant(&mut judge, 0, 1)?;
        segment(&mut judge, Station::Host, Flags::SYN, CLIENT_START, 0, &[])?;
        segment(
            &mut judge,
            old,
            Flags::SYN | Flags::ACK,
            SERVER_START,
            client,
            &[],
        )?;
        segment(
            &mut judge,
            Station::Host,
            Flags::ACK,
            client,
            SERVER_START + 1,
            &[7; 10],
        )?;
        segment(
            &mut judge,
            old,
            Flags::ACK,
            SERVER_START + 1,
            client.wrapping_add(10),
            b"one",
        )?;
        grant(&mut judge, 1, 2)?;
        segment(
            &mut judge,
            new,
            Flags::ACK,
            SERVER_START + 1,
            client.wrapping_add(10),
            b"onetwo",
        )?;
        segment(
            &mut judge,
            Station::Host,
            Flags::ACK,
            client.wrapping_add(10),
            SERVER_START + 7,
            &[8; 10],
        )?;
        Ok(judge)
    }

    #[test]
    fn a_second_primary_is_told_from_a_late_one_by_its_frames() -> Result<()> {
        let old = Station::Machine(0);
        let held = CLIENT_START.wrapping_add(11);
        let late = |acknowledged, text: &[u8]| {
            segment(
                &mut taken_over()?,
                old,
                Flags::ACK,
                SERVER_START + 4,
                acknowledged,
                text,
            )
        };
        late(held, b"two")?;
        assert!(late(held, b"twO").is_err(), "another byte passed");
        assert!(
            late(held.wrapping_add(10), b"two").is_err(),
            "a primary without a fence passed"
        );
        let mut judge = taken_over()?;
        assert!(
            segment(
                &mut judge,
                old,
                Flags::SYN | Flags::ACK,
                SERVER_START + 1,
                held,
                &[]
            )
            .is_err(),
            "a second start passed"
        );
        assert!(
            segment(
                &mut judge,
                Station::Machine(2),
                Flags::ACK,
                SERVER_START + 7,
                held,
                b"x"
            )
            .is_err(),
            "a machine without a term passed"
        );
        Ok(())
    }

    #[test]
    fn a_primary_waits_and_its_successor_has_all_that_was_acknowledged() -> Result<()> {
        let client = CLIENT_START.wrapping_add(1);
        let answer = |judge: &mut Judge, machine, acknowledged, flags| {
            let from = Station::Machine(machine);
            segment(judge, from, flags, SERVER_START + 1, acknowledged, &[])
        };
        let paired = || -> Result<Judge> {
            let (mut judge, mut down, mut up) = (Judge::default(), 0, 0);
            let standby = Identity([2; 16]);
            grant(&mut judge, 0, 1)?;
            ask(&mut judge, 1, 1)?;
            segment(&mut judge, Station::Host, Flags::SYN, CLIENT_START, 0, &[])?;
            link(&mut judge, 1, &mut up, Message::Hello(standby))?;
            segment(&mut judge, Station::Host, Flags::ACK, client, 0, &[7; 10])?;
            let log = Message::Log {
                term: 1,
                position: 0,
                bytes: Secret(&[0; 20]),
            };
            link(&mut judge, 0, &mut down, log)?;
            segment(
                &mut judge,
                Station::Host,
                Flags::ACK,
                client.wrapping_add(10),
                0,
                &[8; 10],
            )?;
            let pairing = Pairing {
                term: 1,
                standby,
                floor: 0,
            };
            link(&mut judge, 0, &mut down, Message::Pairing(pairing))?;
            let held = Acknowledgement {
                term: 1,
                standby,
                held: 20,
            };
            link(&mut judge, 1, &mut up, Message::Acknowledgement(held))?;
            Ok(judge)
        };
        let mut judge = paired()?;
        answer(&mut judge, 0, client.wrapping_add(10), Flags::ACK)?;
        assert!(
            answer(&mut paired()?, 0, client.wrapping_add(20), Flags::ACK).is_err(),
            "a primary that does not wait passed"
        );
        grant(&mut judge, 1, 2)?;
        assert!(
            answer(&mut judge, 1, client, Flags::ACK).is_err(),
            "a holder without acknowledged input passed"
        );
        assert!(
            answer(
                &mut judge,
                1,
                client.wrapping_add(10),
                Flags::ACK | Flags::RST
            )
            .is_err(),
            "a reset passed"
        );
        answer(&mut judge, 1, client.wrapping_add(20), Flags::ACK)
    }
}
