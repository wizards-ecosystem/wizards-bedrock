#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus_spec, verus_verify};

use crate::Limits;

#[verus_verify]
pub const BYTES: usize = 65;

#[verus_verify]
pub(crate) const MAGIC: [u8; 8] = *b"WZWORLD5";

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Format {
    pub ring: u32,
    pub entry: u64,
}

#[verus_verify]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Header {
    pub per_colour: u32,
    pub mask: u64,
    pub limits: Limits,
    pub precision_ns: u64,
    pub raw_counter: bool,
    pub elapsed: u64,
    pub processes: u32,
}

#[verus_spec(r =>
    requires at + N <= BYTES,
    ensures r@ == bytes@[at as int..at + N],
)]
fn field<const N: usize>(bytes: &[u8; BYTES], at: usize) -> [u8; N] {
    let mut value = [0; N];
    value.copy_from_slice(&bytes[at..at + N]);
    value
}

#[verus_spec(r => ensures r == crate::proof::word(bytes@))]
fn word(bytes: [u8; 4]) -> u32 {
    let [a, b, c, d] = bytes;
    u32::from(a) | (u32::from(b) << 8) | (u32::from(c) << 16) | (u32::from(d) << 24)
}

#[verus_spec(r => ensures r == crate::proof::wide(bytes@))]
fn wide(bytes: [u8; 8]) -> u64 {
    let mut lo = [0; 4];
    let mut hi = [0; 4];
    lo.copy_from_slice(&bytes[..4]);
    hi.copy_from_slice(&bytes[4..]);
    u64::from(word(lo)) | (u64::from(word(hi)) << 32)
}

#[verus_spec(r => ensures crate::proof::word(r@) == x)]
fn put_word(x: u32) -> [u8; 4] {
    proof! { crate::proof::lemma_word(x); }
    [x as u8, (x >> 8) as u8, (x >> 16) as u8, (x >> 24) as u8]
}

#[verus_spec(r => ensures crate::proof::wide(r@) == x)]
fn put_wide(x: u64) -> [u8; 8] {
    proof! { crate::proof::lemma_wide(x); }
    let mut bytes = [0; 8];
    bytes[..4].copy_from_slice(&put_word(x as u32));
    bytes[4..].copy_from_slice(&put_word((x >> 32) as u32));
    bytes
}

#[verus_verify]
impl Header {
    #[verus_spec(r => ensures r == crate::proof::valid_header(self))]
    fn valid(self) -> bool {
        self.per_colour != 0
            && self.mask != 0
            && self.precision_ns != 0
            && self.elapsed.is_multiple_of(self.precision_ns)
            && self.processes != 0
            && self.processes <= self.limits.threads
    }
}

#[verus_verify]
impl Format {
    #[verus_spec(r => ensures
        r.is_some() == crate::proof::valid_header(header),
        r matches Some(bytes) ==> crate::proof::decode_header(self, bytes) == Some(header),
    )]
    pub fn encode(self, header: Header) -> Option<[u8; BYTES]> {
        if !header.valid() {
            return None;
        }
        let mut bytes = [0; BYTES];
        bytes[..8].copy_from_slice(&MAGIC);
        bytes[8..12].copy_from_slice(&put_word(self.ring));
        bytes[12..20].copy_from_slice(&put_wide(self.entry));
        bytes[20..24].copy_from_slice(&put_word(header.per_colour));
        bytes[24..32].copy_from_slice(&put_wide(header.mask));
        bytes[32..36].copy_from_slice(&put_word(header.limits.descendants));
        bytes[36..40].copy_from_slice(&put_word(header.limits.threads));
        bytes[40..44].copy_from_slice(&put_word(header.limits.handles));
        bytes[44..52].copy_from_slice(&put_wide(header.precision_ns));
        bytes[52] = if header.raw_counter { 1 } else { 0 };
        bytes[53..61].copy_from_slice(&put_wide(header.elapsed));
        bytes[61..].copy_from_slice(&put_word(header.processes));
        Some(bytes)
    }

    #[verus_spec(r => ensures r == crate::proof::decode_header(self, *bytes))]
    pub fn decode(self, bytes: &[u8; BYTES]) -> Option<Header> {
        if field::<8>(bytes, 0) != MAGIC
            || word(field(bytes, 8)) != self.ring
            || wide(field(bytes, 12)) != self.entry
            || bytes[52] > 1
        {
            return None;
        }
        let header = Header {
            per_colour: word(field(bytes, 20)),
            mask: wide(field(bytes, 24)),
            limits: Limits {
                descendants: word(field(bytes, 32)),
                threads: word(field(bytes, 36)),
                handles: word(field(bytes, 40)),
            },
            precision_ns: wide(field(bytes, 44)),
            raw_counter: bytes[52] == 1,
            elapsed: wide(field(bytes, 53)),
            processes: word(field(bytes, 61)),
        };
        if header.valid() { Some(header) } else { None }
    }
}
