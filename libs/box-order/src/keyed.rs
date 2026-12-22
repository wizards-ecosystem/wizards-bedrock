use core::fmt;
use core::hint::black_box;

use bedrock_sha256::{Hasher, InputTooLarge};

use crate::wire::{ORDER_BYTES, Order, Refusal, Sequence};

pub const KEY_BYTES: usize = 32;
pub const SIGNED_BYTES: usize = ORDER_BYTES + TAG_BYTES;

const TAG_BYTES: usize = 32;
const BLOCK_BYTES: usize = 64;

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
        order.copy_from_slice(&self.encode());
        tag.copy_from_slice(&key.tag(order)?);
        Ok(signed)
    }
}

#[derive(Debug)]
pub struct Verifier {
    key: Key,
    sequence: Sequence,
}

impl Verifier {
    pub const fn new(key: Key) -> Self {
        Self {
            key,
            sequence: Sequence::new(),
        }
    }

    pub fn admit(&mut self, signed: &[u8; SIGNED_BYTES]) -> Result<Order, Refusal> {
        let (order, claimed) = signed.split_first_chunk().ok_or(Refusal::Malformed)?;
        let tag = self.key.tag(order).map_err(|_| Refusal::Unproven)?;
        let difference = tag
            .iter()
            .zip(claimed)
            .fold(0, |difference, (ours, theirs)| {
                black_box(difference | (ours ^ theirs))
            });
        self.sequence.admit(order, difference == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::{Key, Verifier};
    use crate::wire::{Order, Refusal, Verb};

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
