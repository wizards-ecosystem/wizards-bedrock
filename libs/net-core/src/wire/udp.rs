use core::fmt;

use super::checksum::Checksum;
use super::ipv4::{self, Protocol};
use super::read;

pub(crate) const HEADER_BYTES: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    pub source_port: u16,
    pub destination_port: u16,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Truncated,
    Length,
    Checksum,
    ShortBuffer,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => formatter.write_str("truncated UDP header"),
            Self::Length => formatter.write_str("invalid UDP length"),
            Self::Checksum => formatter.write_str("wrong UDP checksum"),
            Self::ShortBuffer => formatter.write_str("no room for a UDP datagram"),
        }
    }
}

impl core::error::Error for Error {}

pub fn parse(addresses: ipv4::Header, datagram: &[u8]) -> Result<(Header, &[u8]), Error> {
    if datagram.len() < HEADER_BYTES {
        return Err(Error::Truncated);
    }
    let length = u16::from_be_bytes(read(datagram, 4).ok_or(Error::Truncated)?);
    let datagram = datagram.get(..usize::from(length)).ok_or(Error::Length)?;
    let payload = datagram.get(HEADER_BYTES..).ok_or(Error::Length)?;
    // A zero checksum means the sender computed none.
    if read(datagram, 6) != Some([0, 0])
        && Checksum::pseudo_header(addresses, Protocol::Udp, length)
            .add(datagram)
            .finish()
            != 0
    {
        return Err(Error::Checksum);
    }
    let header = Header {
        source_port: u16::from_be_bytes(read(datagram, 0).ok_or(Error::Truncated)?),
        destination_port: u16::from_be_bytes(read(datagram, 2).ok_or(Error::Truncated)?),
    };
    Ok((header, payload))
}

pub fn emit(
    addresses: ipv4::Header,
    header: Header,
    payload: &[u8],
    out: &mut [u8],
) -> Result<usize, Error> {
    let length = payload
        .len()
        .checked_add(HEADER_BYTES)
        .ok_or(Error::Length)?;
    let field = u16::try_from(length).map_err(|_| Error::Length)?;
    let (head, body) = out
        .get_mut(..length)
        .and_then(<[u8]>::split_first_chunk_mut::<HEADER_BYTES>)
        .ok_or(Error::ShortBuffer)?;
    *head = [0; HEADER_BYTES];
    head[..2].copy_from_slice(&header.source_port.to_be_bytes());
    head[2..4].copy_from_slice(&header.destination_port.to_be_bytes());
    head[4..6].copy_from_slice(&field.to_be_bytes());
    body.copy_from_slice(payload);
    let checksum = match Checksum::pseudo_header(addresses, Protocol::Udp, field)
        .add(head)
        .add(body)
        .finish()
    {
        0 => u16::MAX,
        sum => sum,
    };
    head[6..].copy_from_slice(&checksum.to_be_bytes());
    Ok(length)
}
