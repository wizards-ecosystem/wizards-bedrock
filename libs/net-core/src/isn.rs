use core::fmt;
use core::net::SocketAddrV4;

use crate::sequence::SequenceNumber;

const TICK_NS: u64 = 4_000;

pub struct IsnGenerator {
    key: u128,
}

impl fmt::Debug for IsnGenerator {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IsnGenerator")
            .finish_non_exhaustive()
    }
}

impl IsnGenerator {
    pub const fn new(key: [u8; 16]) -> Self {
        Self {
            key: u128::from_le_bytes(key),
        }
    }

    pub fn generate(
        &self,
        now_ns: u64,
        local: SocketAddrV4,
        remote: SocketAddrV4,
    ) -> SequenceNumber {
        let mut connection = [0; 12];
        connection[..4].copy_from_slice(&local.ip().octets());
        connection[4..6].copy_from_slice(&local.port().to_be_bytes());
        connection[6..10].copy_from_slice(&remote.ip().octets());
        connection[10..].copy_from_slice(&remote.port().to_be_bytes());
        let clock = (now_ns / TICK_NS) as u32;
        SequenceNumber(clock).advance(self.hash(&connection) as u32)
    }

    // Unrelated to an initial number as long as the message is not twelve bytes long.
    pub(crate) fn hash(&self, message: &[u8]) -> u64 {
        sip_hash(self.key, message)
    }
}

// SipHash-2-4, from Aumasson and Bernstein, "SipHash: a fast short-input PRF".
pub(crate) fn sip_hash(key: u128, message: &[u8]) -> u64 {
    let (low, high) = (key as u64, (key >> 64) as u64);
    let mut state = [
        low ^ 0x736f_6d65_7073_6575,
        high ^ 0x646f_7261_6e64_6f6d,
        low ^ 0x6c79_6765_6e65_7261,
        high ^ 0x7465_6462_7974_6573,
    ];
    let (words, tail) = message.as_chunks::<8>();
    let mut last = [0; 8];
    last[..tail.len()].copy_from_slice(tail);
    last[7] = message.len() as u8;
    for word in words.iter().chain([&last]) {
        let word = u64::from_le_bytes(*word);
        state[3] ^= word;
        sip_round(&mut state);
        sip_round(&mut state);
        state[0] ^= word;
    }
    state[2] ^= 0xff;
    for _ in 0..4 {
        sip_round(&mut state);
    }
    state[0] ^ state[1] ^ state[2] ^ state[3]
}

fn sip_round([a, b, c, d]: &mut [u64; 4]) {
    *a = a.wrapping_add(*b);
    *b = b.rotate_left(13) ^ *a;
    *a = a.rotate_left(32);
    *c = c.wrapping_add(*d);
    *d = d.rotate_left(16) ^ *c;
    *a = a.wrapping_add(*d);
    *d = d.rotate_left(21) ^ *a;
    *c = c.wrapping_add(*b);
    *b = b.rotate_left(17) ^ *c;
    *c = c.rotate_left(32);
}
