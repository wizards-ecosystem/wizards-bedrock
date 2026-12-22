#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

use core::fmt;
use core::hint::black_box;

use bedrock_sha256::{Hasher, InputTooLarge};

pub const KEY_BYTES: usize = 32;
pub const SIGNED_BYTES: usize = ORDER_BYTES + TAG_BYTES;

const ORDER_BYTES: usize = 24;
const TAG_BYTES: usize = 32;
const BLOCK_BYTES: usize = 64;
const MAGIC: [u8; 4] = *b"BOX1";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verb {
    Start,
    // The box to copy, or none for the frozen image no order has touched.
    Clone { from: Option<u16> },
    Stop,
    Kill,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Order {
    pub verb: Verb,
    // Never zero.
    pub subject: u16,
    pub group: u32,
    pub sequence: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    Unproven,
    Malformed,
    Replayed,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unproven => "the order does not carry the key's tag",
            Self::Malformed => "the order is not one this version defines",
            Self::Replayed => "the order's sequence is not above the last one",
        })
    }
}

impl core::error::Error for Refusal {}

#[derive(Clone)]
pub struct Key([u8; KEY_BYTES]);

impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(..)")
    }
}

impl Key {
    pub const fn new(bytes: [u8; KEY_BYTES]) -> Self {
        Self(bytes)
    }

    fn tag(&self, message: &[u8]) -> Result<[u8; TAG_BYTES], InputTooLarge> {
        let pad = |fill: u8| {
            let mut block = [fill; BLOCK_BYTES];
            for (byte, key) in block.iter_mut().zip(self.0) {
                *byte ^= key;
            }
            block
        };
        let hash = |pad: [u8; BLOCK_BYTES], bytes: &[u8]| {
            let mut hasher = Hasher::new();
            hasher.update(&pad)?;
            hasher.update(bytes)?;
            Ok(hasher.finish())
        };
        hash(pad(0x5c), &hash(pad(0x36), message)?)
    }
}

impl Order {
    pub fn sign(self, key: &Key) -> Result<[u8; SIGNED_BYTES], InputTooLarge> {
        let mut signed = [0; SIGNED_BYTES];
        let (order, tag) = signed.split_at_mut(ORDER_BYTES);
        let (verb, from) = match self.verb {
            Verb::Start => (1u16, 0),
            Verb::Clone { from } => (2, from.unwrap_or(0)),
            Verb::Stop => (3, 0),
            Verb::Kill => (4, 0),
        };
        order[..4].copy_from_slice(&MAGIC);
        order[4..6].copy_from_slice(&verb.to_le_bytes());
        order[6..8].copy_from_slice(&self.subject.to_le_bytes());
        order[8..12].copy_from_slice(&self.group.to_le_bytes());
        order[12..14].copy_from_slice(&from.to_le_bytes());
        order[16..].copy_from_slice(&self.sequence.to_le_bytes());
        tag.copy_from_slice(&key.tag(order)?);
        Ok(signed)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
        let half = |at: usize| Some(u16::from_le_bytes(bytes.get(at..at + 2)?.try_into().ok()?));
        let from = half(12)?;
        let verb = match (half(4)?, from) {
            (1, 0) => Verb::Start,
            (2, 0) => Verb::Clone { from: None },
            (2, from) => Verb::Clone { from: Some(from) },
            (3, 0) => Verb::Stop,
            (4, 0) => Verb::Kill,
            _ => return None,
        };
        let subject = half(6)?;
        (bytes.starts_with(&MAGIC) && half(14)? == 0 && subject != 0).then_some(Self {
            verb,
            subject,
            group: u32::from_le_bytes(bytes.get(8..12)?.try_into().ok()?),
            sequence: u64::from_le_bytes(bytes.get(16..24)?.try_into().ok()?),
        })
    }
}

#[derive(Debug)]
pub struct Verifier {
    key: Key,
    last: u64,
}

impl Verifier {
    pub const fn new(key: Key) -> Self {
        Self { key, last: 0 }
    }

    pub fn admit(&mut self, signed: &[u8; SIGNED_BYTES]) -> Result<Order, Refusal> {
        let (bytes, claimed) = signed.split_at(ORDER_BYTES);
        let tag = self.key.tag(bytes).map_err(|_| Refusal::Unproven)?;
        let difference = tag
            .iter()
            .zip(claimed)
            .fold(0, |difference, (ours, theirs)| {
                black_box(difference | (ours ^ theirs))
            });
        if difference != 0 {
            return Err(Refusal::Unproven);
        }
        let order = Order::decode(bytes).ok_or(Refusal::Malformed)?;
        if order.sequence <= self.last {
            return Err(Refusal::Replayed);
        }
        self.last = order.sequence;
        Ok(order)
    }
}

#[cfg(test)]
mod tests {
    use super::{Key, Order, Refusal, Verb, Verifier};

    #[test]
    fn only_a_fresh_order_under_the_key_is_admitted() {
        // RFC 4231 case 1: a short key is padded with zeros to the hash block.
        let mut bytes = [0; 32];
        bytes[..20].fill(0x0b);
        let key = Key::new(bytes);
        let tag = key.tag(b"Hi There").unwrap();
        assert_eq!(tag[..8], [0xb0, 0x34, 0x4c, 0x61, 0xd8, 0xdb, 0x38, 0x53]);

        let order = Order {
            verb: Verb::Clone { from: Some(3) },
            subject: 9,
            group: 7,
            sequence: 5,
        };
        let signed = order.sign(&key).unwrap();
        let mut verifier = Verifier::new(key);
        for at in 0..signed.len() {
            let mut forged = signed;
            forged[at] ^= 1;
            assert_eq!(verifier.admit(&forged), Err(Refusal::Unproven));
        }
        assert_eq!(verifier.admit(&signed), Ok(order));
        assert_eq!(verifier.admit(&signed), Err(Refusal::Replayed));
    }
}
