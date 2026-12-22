use core::net::SocketAddrV4;

use crate::storage::Frame;
use crate::wire::arp::{self, Operation};
use crate::wire::ethernet::{self, EtherType, MacAddress};
use crate::wire::ipv4::{self, Ipv4Address, Protocol};

const LINK_BYTES: usize = ethernet::HEADER_BYTES;
// Ethernet's minimum without the checksum the card adds.
const MINIMUM_FRAME_BYTES: usize = 60;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Interface {
    pub hardware: MacAddress,
    pub address: Ipv4Address,
    pub prefix_length: u8,
    pub gateway: Option<Ipv4Address>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Peer {
    pub(crate) hardware: MacAddress,
    pub(crate) address: Ipv4Address,
}

impl Interface {
    pub(crate) fn is_usable(&self) -> bool {
        self.prefix_length <= 32
            && !self.hardware.is_multicast()
            && self.names_one_host(self.address)
            && self
                .gateway
                .is_none_or(|gateway| self.is_local(gateway) && self.is_host(gateway))
    }

    // Whether the address can be that of one other host.
    pub(crate) fn is_host(&self, address: Ipv4Address) -> bool {
        address != self.address && self.names_one_host(address)
    }

    pub(crate) fn is_local(&self, address: Ipv4Address) -> bool {
        (address.to_bits() ^ self.address.to_bits()) & self.mask() == 0
    }

    pub(crate) fn next_hop(&self, address: Ipv4Address) -> Option<Ipv4Address> {
        if self.is_local(address) {
            Some(address)
        } else {
            self.gateway
        }
    }

    pub(crate) fn can_reach(&self, remote: SocketAddrV4) -> bool {
        remote.port() != 0 && self.is_host(*remote.ip()) && self.next_hop(*remote.ip()).is_some()
    }

    fn mask(&self) -> u32 {
        match self.prefix_length {
            0 => 0,
            length => u32::MAX << 32_u8.saturating_sub(length),
        }
    }

    // The broadcast address of the subnet and its old form with no host bit set name every host.
    fn names_one_host(&self, address: Ipv4Address) -> bool {
        let host = address.to_bits() & !self.mask();
        let subnet_wide = self.prefix_length < 31
            && self.is_local(address)
            && (host == 0 || host == !self.mask());
        !address.is_unspecified()
            && !address.is_multicast()
            && !address.is_broadcast()
            && !address.is_loopback()
            && !subnet_wide
    }

    pub(crate) fn emit_arp(
        &self,
        operation: Operation,
        target: Peer,
        out: &mut Frame,
    ) -> Option<usize> {
        let packet = arp::Packet {
            operation,
            sender_hardware: self.hardware,
            sender_protocol: self.address,
            target_hardware: target.hardware,
            target_protocol: target.address,
        };
        let length = arp::emit(packet, &mut out[LINK_BYTES..]).ok()?;
        self.finish(target.hardware, EtherType::Arp, length, out)
    }

    pub(crate) fn emit_ipv4(
        &self,
        identification: u16,
        peer: Peer,
        protocol: Protocol,
        out: &mut Frame,
        emit_payload: impl FnOnce(ipv4::Header, &mut [u8]) -> Option<usize>,
    ) -> Option<usize> {
        let header = ipv4::Header {
            source: self.address,
            destination: peer.address,
            protocol,
        };
        let packet = &mut out[LINK_BYTES..];
        let payload = emit_payload(header, &mut packet[ipv4::HEADER_BYTES..])?;
        let length = ipv4::emit(header, identification, payload, packet).ok()?;
        self.finish(peer.hardware, EtherType::Ipv4, length + payload, out)
    }

    fn finish(
        &self,
        destination: MacAddress,
        ether_type: EtherType,
        payload: usize,
        out: &mut Frame,
    ) -> Option<usize> {
        let header = ethernet::Header {
            destination,
            source: self.hardware,
            ether_type,
        };
        let length = ethernet::emit(header, out).ok()? + payload;
        let padded = length.max(MINIMUM_FRAME_BYTES);
        out.get_mut(length..padded)?.fill(0);
        Some(padded)
    }
}
