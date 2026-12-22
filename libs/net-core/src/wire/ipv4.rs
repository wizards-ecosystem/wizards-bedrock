use core::fmt;

use super::checksum::Checksum;
use super::read;

pub use core::net::Ipv4Addr as Ipv4Address;

pub const HEADER_BYTES: usize = 20;

const VERSION_AND_LENGTH: u8 = 0x45;
const TIME_TO_LIVE: u8 = 64;
const MORE_FRAGMENTS: u16 = 0x2000;
pub(super) const FRAGMENT_OFFSET: u16 = 0x1fff;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Protocol {
    Icmp = 1,
    Tcp = 6,
    Udp = 17,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    pub source: Ipv4Address,
    pub destination: Ipv4Address,
    pub protocol: Protocol,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Truncated,
    Version,
    HeaderLength,
    TotalLength,
    Checksum,
    Fragment,
    Source,
    UnsupportedProtocol(u8),
    ShortBuffer,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => formatter.write_str("truncated IPv4 header"),
            Self::Version => formatter.write_str("IP version is not 4"),
            Self::HeaderLength => formatter.write_str("invalid IPv4 header length"),
            Self::TotalLength => formatter.write_str("invalid IPv4 total length"),
            Self::Checksum => formatter.write_str("wrong IPv4 header checksum"),
            Self::Fragment => formatter.write_str("fragmented IPv4 datagram"),
            Self::Source => formatter.write_str("IPv4 source that cannot send"),
            Self::UnsupportedProtocol(value) => {
                write!(formatter, "unsupported IPv4 protocol {value}")
            }
            Self::ShortBuffer => formatter.write_str("no room for an IPv4 header"),
        }
    }
}

impl core::error::Error for Error {}

pub(super) fn header_length(packet: &[u8]) -> Result<usize, Error> {
    if packet.len() < HEADER_BYTES {
        return Err(Error::Truncated);
    }
    let [first] = read(packet, 0).ok_or(Error::Truncated)?;
    if first >> 4 != 4 {
        return Err(Error::Version);
    }
    let length = usize::from(first & 0x0f) * 4;
    if length < HEADER_BYTES || length > packet.len() {
        return Err(Error::HeaderLength);
    }
    Ok(length)
}

pub(super) fn fields(packet: &[u8]) -> Result<Header, Error> {
    let [number] = read(packet, 9).ok_or(Error::Truncated)?;
    let protocol = match number {
        1 => Protocol::Icmp,
        6 => Protocol::Tcp,
        17 => Protocol::Udp,
        _ => return Err(Error::UnsupportedProtocol(number)),
    };
    Ok(Header {
        source: Ipv4Address::from_octets(read(packet, 12).ok_or(Error::Truncated)?),
        destination: Ipv4Address::from_octets(read(packet, 16).ok_or(Error::Truncated)?),
        protocol,
    })
}

pub fn parse(packet: &[u8]) -> Result<(Header, &[u8]), Error> {
    let header_length = header_length(packet)?;
    let total = u16::from_be_bytes(read(packet, 2).ok_or(Error::Truncated)?);
    let payload = packet
        .get(header_length..usize::from(total))
        .ok_or(Error::TotalLength)?;
    let head = packet.get(..header_length).ok_or(Error::HeaderLength)?;
    if Checksum::default().add(head).finish() != 0 {
        return Err(Error::Checksum);
    }
    let fragment = u16::from_be_bytes(read(packet, 6).ok_or(Error::Truncated)?);
    if fragment & (MORE_FRAGMENTS | FRAGMENT_OFFSET) != 0 {
        return Err(Error::Fragment);
    }
    let header = fields(packet)?;
    let source = header.source;
    if source.is_unspecified()
        || source.is_multicast()
        || source.is_broadcast()
        || source.is_loopback()
    {
        return Err(Error::Source);
    }
    Ok((header, payload))
}

pub fn emit(
    header: Header,
    identification: u16,
    payload_length: usize,
    out: &mut [u8],
) -> Result<usize, Error> {
    let total = payload_length
        .checked_add(HEADER_BYTES)
        .and_then(|total| u16::try_from(total).ok())
        .ok_or(Error::TotalLength)?;
    let target = out
        .first_chunk_mut::<HEADER_BYTES>()
        .ok_or(Error::ShortBuffer)?;
    *target = [0; HEADER_BYTES];
    target[0] = VERSION_AND_LENGTH;
    target[2..4].copy_from_slice(&total.to_be_bytes());
    target[4..6].copy_from_slice(&identification.to_be_bytes());
    target[8] = TIME_TO_LIVE;
    target[9] = header.protocol as u8;
    target[12..16].copy_from_slice(&header.source.octets());
    target[16..].copy_from_slice(&header.destination.octets());
    let checksum = Checksum::default().add(target).finish();
    target[10..12].copy_from_slice(&checksum.to_be_bytes());
    Ok(HEADER_BYTES)
}
