use std::collections::{BTreeMap, HashMap};

use ::takeover::{Ask, Grant, Identity};
use anyhow::{Context, Result, bail, ensure};
use net_core::sequence::SequenceNumber;
use net_core::wire::ethernet::{self, EtherType};
use net_core::wire::ipv4::{self, Protocol};
use net_core::wire::tcp::{self, Flags};
use net_core::wire::{arp, udp};

use super::{ARBITER_PORT, SERVICE, SERVICE_HARDWARE, SERVICE_PORT};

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
    // One past the highest sequence number of the client that was carried to a machine.
    carried: SequenceNumber,
    start: Option<SequenceNumber>,
    // By distance from `start`.
    sent: Vec<Option<Symbol>>,
}

// Tells a right takeover from a wrong one by the frames alone.
#[derive(Default)]
pub(super) struct Judge {
    identities: HashMap<[u8; 16], usize>,
    grants: BTreeMap<u64, Identity>,
    // The newest term whose holder has sent from the service's address.
    spoken: u64,
    // What a machine may still acknowledge once the holder of a later term has spoken. It is none
    // when no client had sent anything by then.
    fences: HashMap<usize, Option<SequenceNumber>>,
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
                    self.requested(machine, packet)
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

    // The newest term the machine was granted.
    pub(super) fn term_of(&self, machine: usize) -> Option<u64> {
        self.grants
            .iter()
            .rev()
            .find(|(_, identity)| self.identities.get(&identity.0) == Some(&machine))
            .map(|(&term, _)| term)
    }

    fn requested(&mut self, machine: usize, packet: Option<(ipv4::Header, &[u8])>) -> Result<()> {
        let Some((addresses, datagram)) = packet.filter(|(it, _)| it.protocol == Protocol::Udp)
        else {
            return Ok(());
        };
        let (ports, bytes) = udp::parse(addresses, datagram).context("reading a datagram")?;
        if ports.destination_port != ARBITER_PORT {
            return Ok(());
        }
        let Ask { asker, .. } = Ask::decode(bytes).context("reading a request for a term")?;
        let owner = *self.identities.entry(asker.0).or_insert(machine);
        ensure!(
            owner == machine,
            "machines {} and {} use one identity",
            owner + 1,
            machine + 1
        );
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
            carried: next,
            start: None,
            sent: Vec::new(),
        });
        ensure!(
            stream.client_port == header.source_port,
            "the client opened a second connection"
        );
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
        let Some((addresses, segment)) = packet.filter(|(it, _)| it.protocol == Protocol::Tcp)
        else {
            return Ok(());
        };
        let (header, text) = tcp::parse(addresses, segment)
            .with_context(|| format!("reading what machine {name} sent for the service"))?;
        let fence = self.fences.get(&machine).copied();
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
    use net_core::wire::ethernet::MacAddress;
    use net_core::wire::ipv4::Ipv4Address;

    use super::super::HOST;
    use super::*;

    const CLIENT_PORT: u16 = 40000;
    const CLIENT_START: u32 = u32::MAX - 5;
    const SERVER_START: u32 = 900;

    fn show(
        judge: &mut Judge,
        from: Station,
        source: Ipv4Address,
        protocol: Protocol,
        body: &[u8],
    ) -> Result<()> {
        let is_host = from == Station::Host;
        let destination = match (is_host, protocol) {
            (true, Protocol::Tcp) => SERVICE,
            (true, _) => Ipv4Address::new(10, 77, 1, 1),
            (false, _) => HOST,
        };
        let addresses = ipv4::Header {
            source,
            destination,
            protocol,
        };
        let mut packet = [0; 256];
        let head = ipv4::emit(addresses, 0, body.len(), &mut packet)?;
        packet[head..head + body.len()].copy_from_slice(body);
        let hardware = if source == SERVICE {
            SERVICE_HARDWARE
        } else {
            MacAddress([0x02, 0x42, 0x54, 0x4b, 1, 1])
        };
        let header = ethernet::Header {
            destination: MacAddress::BROADCAST,
            source: hardware,
            ether_type: EtherType::Ipv4,
        };
        judge.observe(from, header, &packet[..head + body.len()])
    }

    fn grant(judge: &mut Judge, machine: usize, term: u64) -> Result<()> {
        let own = Ipv4Address::new(10, 77, 1, machine as u8);
        let identity = Identity([machine as u8 + 1; 16]);
        let ask = Ask {
            term,
            asker: identity,
        }
        .encode();
        let answer = Grant {
            term,
            holder: identity,
        }
        .encode();
        for (from, source, destination, ports, bytes) in [
            (Station::Machine(machine), own, HOST, (9, ARBITER_PORT), ask),
            (
                Station::Host,
                HOST,
                Ipv4Address::new(10, 77, 1, 1),
                (ARBITER_PORT, 9),
                answer,
            ),
        ] {
            let addresses = ipv4::Header {
                source,
                destination,
                protocol: Protocol::Udp,
            };
            let header = udp::Header {
                source_port: ports.0,
                destination_port: ports.1,
            };
            let mut body = [0; 64];
            let length = udp::emit(addresses, header, &bytes, &mut body)?;
            show(judge, from, source, Protocol::Udp, &body[..length])?;
        }
        Ok(())
    }

    fn segment(
        judge: &mut Judge,
        from: Station,
        flags: Flags,
        sequence: u32,
        acknowledged: u32,
        text: &[u8],
    ) -> Result<()> {
        let (source, destination, source_port, destination_port) = match from {
            Station::Host => (HOST, SERVICE, CLIENT_PORT, SERVICE_PORT),
            Station::Machine(_) => (SERVICE, HOST, SERVICE_PORT, CLIENT_PORT),
        };
        let header = tcp::Header {
            source_port,
            destination_port,
            sequence,
            acknowledgment: acknowledged,
            flags,
            window: 1000,
            urgent_pointer: 0,
            maximum_segment_size: None,
            window_scale: None,
        };
        let addresses = ipv4::Header {
            source,
            destination,
            protocol: Protocol::Tcp,
        };
        let mut body = [0; 128];
        let length = tcp::emit(addresses, header, &[text], &mut body)?;
        show(judge, from, source, Protocol::Tcp, &body[..length])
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
}
