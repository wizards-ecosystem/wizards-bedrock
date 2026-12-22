use core::fmt;
use core::ops::BitOr;

use super::checksum::Checksum;
use super::ipv4::{self, Protocol};
use super::read;

const HEADER_BYTES: usize = 20;
// Both options this emits, each padded to a word.
const OPTION_BYTES: usize = 4;
const MAXIMUM_WINDOW_SCALE: u8 = 14;

mod option {
    pub(super) const END: u8 = 0;
    pub(super) const NO_OPERATION: u8 = 1;
    pub(super) const MAXIMUM_SEGMENT_SIZE: u8 = 2;
    pub(super) const WINDOW_SCALE: u8 = 3;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Flags(u8);

impl Flags {
    pub const FIN: Self = Self(0x01);
    pub const SYN: Self = Self(0x02);
    pub const RST: Self = Self(0x04);
    pub const PSH: Self = Self(0x08);
    pub const ACK: Self = Self(0x10);
    pub const URG: Self = Self(0x20);

    // The two congestion notification bits above these are ignored.
    const KNOWN: u8 = 0x3f;

    pub const fn contains(self, flags: Self) -> bool {
        self.0 & flags.0 == flags.0
    }
}

impl BitOr for Flags {
    type Output = Self;

    fn bitor(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    pub source_port: u16,
    pub destination_port: u16,
    pub sequence: u32,
    pub acknowledgment: u32,
    pub flags: Flags,
    pub window: u16,
    pub urgent_pointer: u16,
    pub maximum_segment_size: Option<u16>,
    pub window_scale: Option<u8>,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Truncated,
    DataOffset,
    Length,
    Checksum,
    Option,
    ShortBuffer,
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Truncated => formatter.write_str("truncated TCP header"),
            Self::DataOffset => formatter.write_str("invalid TCP data offset"),
            Self::Length => formatter.write_str("TCP segment too long for IPv4"),
            Self::Checksum => formatter.write_str("wrong TCP checksum"),
            Self::Option => formatter.write_str("invalid TCP option length"),
            Self::ShortBuffer => formatter.write_str("no room for a TCP segment"),
        }
    }
}

impl core::error::Error for Error {}

impl Header {
    // Outside a SYN both known options are skipped like any other, so a peer cannot change them.
    fn read_options(&mut self, mut options: &[u8]) -> Result<(), Error> {
        let opening = self.flags.contains(Flags::SYN);
        while let Some((&kind, rest)) = options.split_first() {
            match kind {
                option::END => break,
                option::NO_OPERATION => options = rest,
                _ => {
                    let length = usize::from(*rest.first().ok_or(Error::Option)?);
                    let (whole, tail) = options
                        .split_at_checked(length)
                        .filter(|_| length >= 2)
                        .ok_or(Error::Option)?;
                    match (kind, whole) {
                        _ if !opening => {}
                        (option::MAXIMUM_SEGMENT_SIZE, &[_, _, high, low]) => {
                            self.maximum_segment_size
                                .get_or_insert(u16::from_be_bytes([high, low]));
                        }
                        (option::WINDOW_SCALE, &[_, _, shift]) => {
                            self.window_scale
                                .get_or_insert(shift.min(MAXIMUM_WINDOW_SCALE));
                        }
                        (option::MAXIMUM_SEGMENT_SIZE | option::WINDOW_SCALE, _) => {
                            return Err(Error::Option);
                        }
                        _ => {}
                    }
                    options = tail;
                }
            }
        }
        Ok(())
    }
}

pub fn parse(addresses: ipv4::Header, segment: &[u8]) -> Result<(Header, &[u8]), Error> {
    if segment.len() < HEADER_BYTES {
        return Err(Error::Truncated);
    }
    let [offset, flags] = read(segment, 12).ok_or(Error::Truncated)?;
    let data_offset = usize::from(offset >> 4) * 4;
    let options = segment
        .get(HEADER_BYTES..data_offset)
        .ok_or(Error::DataOffset)?;
    let payload = segment.get(data_offset..).ok_or(Error::DataOffset)?;
    let length = u16::try_from(segment.len()).map_err(|_| Error::Length)?;
    if Checksum::pseudo_header(addresses, Protocol::Tcp, length)
        .add(segment)
        .finish()
        != 0
    {
        return Err(Error::Checksum);
    }
    let mut header = Header {
        source_port: u16::from_be_bytes(read(segment, 0).ok_or(Error::Truncated)?),
        destination_port: u16::from_be_bytes(read(segment, 2).ok_or(Error::Truncated)?),
        sequence: u32::from_be_bytes(read(segment, 4).ok_or(Error::Truncated)?),
        acknowledgment: u32::from_be_bytes(read(segment, 8).ok_or(Error::Truncated)?),
        flags: Flags(flags & Flags::KNOWN),
        window: u16::from_be_bytes(read(segment, 14).ok_or(Error::Truncated)?),
        urgent_pointer: u16::from_be_bytes(read(segment, 18).ok_or(Error::Truncated)?),
        maximum_segment_size: None,
        window_scale: None,
    };
    header.read_options(options)?;
    Ok((header, payload))
}

// The payload comes in parts so that a wrapped byte ring needs no staging copy.
pub fn emit(
    addresses: ipv4::Header,
    header: Header,
    payload: &[&[u8]],
    out: &mut [u8],
) -> Result<usize, Error> {
    let options = [
        header.maximum_segment_size.map(|size| {
            let [high, low] = size.to_be_bytes();
            [option::MAXIMUM_SEGMENT_SIZE, 4, high, low]
        }),
        header
            .window_scale
            .map(|shift| [option::WINDOW_SCALE, 3, shift, option::END]),
    ];
    let data_offset = HEADER_BYTES + options.iter().flatten().count() * OPTION_BYTES;
    let length = payload
        .iter()
        .try_fold(data_offset, |length, part| length.checked_add(part.len()))
        .ok_or(Error::Length)?;
    let field = u16::try_from(length).map_err(|_| Error::Length)?;
    let segment = out.get_mut(..length).ok_or(Error::ShortBuffer)?;
    let (head, mut rest) = segment
        .split_first_chunk_mut::<HEADER_BYTES>()
        .ok_or(Error::ShortBuffer)?;
    *head = [0; HEADER_BYTES];
    head[..2].copy_from_slice(&header.source_port.to_be_bytes());
    head[2..4].copy_from_slice(&header.destination_port.to_be_bytes());
    head[4..8].copy_from_slice(&header.sequence.to_be_bytes());
    head[8..12].copy_from_slice(&header.acknowledgment.to_be_bytes());
    head[12] = (data_offset as u8 / 4) << 4;
    head[13] = header.flags.0;
    head[14..16].copy_from_slice(&header.window.to_be_bytes());
    head[18..].copy_from_slice(&header.urgent_pointer.to_be_bytes());
    let options = options.iter().flatten().map(<[u8; OPTION_BYTES]>::as_slice);
    for part in options.chain(payload.iter().copied()) {
        let (target, tail) = rest
            .split_at_mut_checked(part.len())
            .ok_or(Error::ShortBuffer)?;
        target.copy_from_slice(part);
        rest = tail;
    }
    let checksum = Checksum::pseudo_header(addresses, Protocol::Tcp, field)
        .add(segment)
        .finish();
    segment[16..18].copy_from_slice(&checksum.to_be_bytes());
    Ok(length)
}
