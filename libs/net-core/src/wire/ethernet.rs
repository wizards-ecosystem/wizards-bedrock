use core::fmt;

use super::read;

pub const HEADER_BYTES: usize = 14;

// Customer tag, service tag and the older stacked tag.
const TAGS: [u16; 3] = [0x8100, 0x88a8, 0x9100];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct MacAddress(pub [u8; 6]);

impl MacAddress {
    pub const BROADCAST: Self = Self([0xff; 6]);

    pub const fn is_multicast(self) -> bool {
        self.0[0] & 1 != 0
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EtherType {
    Ipv4 = 0x0800,
    Arp = 0x0806,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    pub destination: MacAddress,
    pub source: MacAddress,
    pub ether_type: EtherType,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Truncated,
    Tagged,
    UnsupportedType(u16),
    ShortBuffer,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => formatter.write_str("truncated Ethernet header"),
            Self::Tagged => formatter.write_str("VLAN tagged frame"),
            Self::UnsupportedType(value) => write!(formatter, "unsupported EtherType {value:#06x}"),
            Self::ShortBuffer => formatter.write_str("no room for an Ethernet header"),
        }
    }
}

impl core::error::Error for Error {}

pub fn parse(frame: &[u8]) -> Result<(Header, &[u8]), Error> {
    let destination = MacAddress(read(frame, 0).ok_or(Error::Truncated)?);
    let source = MacAddress(read(frame, 6).ok_or(Error::Truncated)?);
    let ether_type = match u16::from_be_bytes(read(frame, 12).ok_or(Error::Truncated)?) {
        0x0800 => EtherType::Ipv4,
        0x0806 => EtherType::Arp,
        value if TAGS.contains(&value) => return Err(Error::Tagged),
        value => return Err(Error::UnsupportedType(value)),
    };
    let payload = frame.get(HEADER_BYTES..).ok_or(Error::Truncated)?;
    let header = Header {
        destination,
        source,
        ether_type,
    };
    Ok((header, payload))
}

pub fn emit(header: Header, out: &mut [u8]) -> Result<usize, Error> {
    let target = out
        .first_chunk_mut::<HEADER_BYTES>()
        .ok_or(Error::ShortBuffer)?;
    target[..6].copy_from_slice(&header.destination.0);
    target[6..12].copy_from_slice(&header.source.0);
    target[12..].copy_from_slice(&(header.ether_type as u16).to_be_bytes());
    Ok(HEADER_BYTES)
}
