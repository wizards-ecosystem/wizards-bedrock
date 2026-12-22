use core::fmt;

use super::checksum::Checksum;
use super::{ipv4, read};

const HEADER_BYTES: usize = 8;
const PORT_UNREACHABLE: u8 = 3;
// An IPv4 header without options and the first eight bytes after it.
pub const QUOTE_BYTES: usize = ipv4::HEADER_BYTES + 8;

mod kind {
    pub(super) const ECHO_REPLY: u8 = 0;
    pub(super) const DESTINATION_UNREACHABLE: u8 = 3;
    pub(super) const ECHO_REQUEST: u8 = 8;
    pub(super) const TIME_EXCEEDED: u8 = 11;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum EchoKind {
    Request,
    Reply,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Echo {
    pub kind: EchoKind,
    pub identifier: u16,
    pub sequence: u16,
}

// The datagram an error answers: its header and the first eight bytes after it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Quote {
    pub header: ipv4::Header,
    pub transport: [u8; 8],
}

impl Quote {
    pub const fn source_port(self) -> u16 {
        let [high, low, ..] = self.transport;
        u16::from_be_bytes([high, low])
    }

    pub const fn destination_port(self) -> u16 {
        let [_, _, high, low, ..] = self.transport;
        u16::from_be_bytes([high, low])
    }

    pub const fn tcp_sequence(self) -> u32 {
        let [_, _, _, _, first, second, third, fourth] = self.transport;
        u32::from_be_bytes([first, second, third, fourth])
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Message<'packet> {
    Echo(Echo, &'packet [u8]),
    DestinationUnreachable { code: u8, quote: Quote },
    TimeExceeded { code: u8, quote: Quote },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Truncated,
    Checksum,
    UnsupportedType(u8),
    Quote(ipv4::Error),
    QuotedFragment,
    ShortBuffer,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => formatter.write_str("truncated ICMP message"),
            Self::Checksum => formatter.write_str("wrong ICMP checksum"),
            Self::UnsupportedType(value) => write!(formatter, "unsupported ICMP type {value}"),
            Self::Quote(error) => write!(formatter, "ICMP quote with {error}"),
            Self::QuotedFragment => formatter.write_str("ICMP quote of a later fragment"),
            Self::ShortBuffer => formatter.write_str("no room for an ICMP message"),
        }
    }
}

impl core::error::Error for Error {}

pub fn parse(message: &[u8]) -> Result<Message<'_>, Error> {
    let data = message.get(HEADER_BYTES..).ok_or(Error::Truncated)?;
    if Checksum::default().add(message).finish() != 0 {
        return Err(Error::Checksum);
    }
    let [kind, code] = read(message, 0).ok_or(Error::Truncated)?;
    match kind {
        kind::ECHO_REQUEST | kind::ECHO_REPLY => {
            let echo = Echo {
                kind: if kind == kind::ECHO_REQUEST {
                    EchoKind::Request
                } else {
                    EchoKind::Reply
                },
                identifier: u16::from_be_bytes(read(message, 4).ok_or(Error::Truncated)?),
                sequence: u16::from_be_bytes(read(message, 6).ok_or(Error::Truncated)?),
            };
            Ok(Message::Echo(echo, data))
        }
        kind::DESTINATION_UNREACHABLE => Ok(Message::DestinationUnreachable {
            code,
            quote: quote(data)?,
        }),
        kind::TIME_EXCEEDED => Ok(Message::TimeExceeded {
            code,
            quote: quote(data)?,
        }),
        _ => Err(Error::UnsupportedType(kind)),
    }
}

// The quote is cut short, so its total length and checksum are not judged.
fn quote(datagram: &[u8]) -> Result<Quote, Error> {
    let header_length = ipv4::header_length(datagram).map_err(Error::Quote)?;
    let fragment = u16::from_be_bytes(read(datagram, 6).ok_or(Error::Truncated)?);
    if fragment & ipv4::FRAGMENT_OFFSET != 0 {
        return Err(Error::QuotedFragment);
    }
    Ok(Quote {
        header: ipv4::fields(datagram).map_err(Error::Quote)?,
        transport: read(datagram, header_length).ok_or(Error::Truncated)?,
    })
}

pub fn emit_echo(echo: Echo, data: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    let kind = match echo.kind {
        EchoKind::Request => kind::ECHO_REQUEST,
        EchoKind::Reply => kind::ECHO_REPLY,
    };
    let [first, second] = echo.identifier.to_be_bytes();
    let [third, fourth] = echo.sequence.to_be_bytes();
    let head = [kind, 0, 0, 0, first, second, third, fourth];
    emit(head, data, out)
}

pub fn emit_port_unreachable(quote: &[u8; QUOTE_BYTES], out: &mut [u8]) -> Result<usize, Error> {
    let kind = kind::DESTINATION_UNREACHABLE;
    emit([kind, PORT_UNREACHABLE, 0, 0, 0, 0, 0, 0], quote, out)
}

fn emit(header: [u8; HEADER_BYTES], data: &[u8], out: &mut [u8]) -> Result<usize, Error> {
    let length = data
        .len()
        .checked_add(HEADER_BYTES)
        .ok_or(Error::ShortBuffer)?;
    let (head, body) = out
        .get_mut(..length)
        .and_then(<[u8]>::split_first_chunk_mut::<HEADER_BYTES>)
        .ok_or(Error::ShortBuffer)?;
    *head = header;
    body.copy_from_slice(data);
    let checksum = Checksum::default().add(head).add(body).finish();
    head[2..4].copy_from_slice(&checksum.to_be_bytes());
    Ok(length)
}
