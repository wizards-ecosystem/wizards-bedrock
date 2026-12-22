use core::fmt;

use super::ethernet::MacAddress;
use super::ipv4::Ipv4Address;
use super::read;

const BYTES: usize = 28;
// Hardware type Ethernet, protocol type IPv4, then their address lengths.
const ETHERNET_IPV4: [u8; 6] = [0, 1, 0x08, 0x00, 6, 4];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Operation {
    Request = 1,
    Reply = 2,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Packet {
    pub operation: Operation,
    pub sender_hardware: MacAddress,
    pub sender_protocol: Ipv4Address,
    pub target_hardware: MacAddress,
    pub target_protocol: Ipv4Address,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Truncated,
    UnsupportedAddresses,
    UnsupportedOperation(u16),
    ShortBuffer,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => formatter.write_str("truncated ARP packet"),
            Self::UnsupportedAddresses => {
                formatter.write_str("ARP for other than IPv4 on Ethernet")
            }
            Self::UnsupportedOperation(value) => {
                write!(formatter, "unsupported ARP operation {value}")
            }
            Self::ShortBuffer => formatter.write_str("no room for an ARP packet"),
        }
    }
}

impl core::error::Error for Error {}

pub fn parse(bytes: &[u8]) -> Result<Packet, Error> {
    let packet = bytes.first_chunk::<BYTES>().ok_or(Error::Truncated)?;
    if read(packet, 0) != Some(ETHERNET_IPV4) {
        return Err(Error::UnsupportedAddresses);
    }
    let operation = match u16::from_be_bytes(read(packet, 6).ok_or(Error::Truncated)?) {
        1 => Operation::Request,
        2 => Operation::Reply,
        value => return Err(Error::UnsupportedOperation(value)),
    };
    Ok(Packet {
        operation,
        sender_hardware: MacAddress(read(packet, 8).ok_or(Error::Truncated)?),
        sender_protocol: Ipv4Address::from_octets(read(packet, 14).ok_or(Error::Truncated)?),
        target_hardware: MacAddress(read(packet, 18).ok_or(Error::Truncated)?),
        target_protocol: Ipv4Address::from_octets(read(packet, 24).ok_or(Error::Truncated)?),
    })
}

pub fn emit(packet: Packet, out: &mut [u8]) -> Result<usize, Error> {
    let target = out.first_chunk_mut::<BYTES>().ok_or(Error::ShortBuffer)?;
    target[..6].copy_from_slice(&ETHERNET_IPV4);
    target[6..8].copy_from_slice(&(packet.operation as u16).to_be_bytes());
    target[8..14].copy_from_slice(&packet.sender_hardware.0);
    target[14..18].copy_from_slice(&packet.sender_protocol.octets());
    target[18..24].copy_from_slice(&packet.target_hardware.0);
    target[24..].copy_from_slice(&packet.target_protocol.octets());
    Ok(BYTES)
}
