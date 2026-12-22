#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

pub mod wire;

use core::fmt;
use core::hint::black_box;

use bedrock_sha256::{Hasher, InputTooLarge};
#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{verus, verus_spec, verus_verify};
use wire::{ORDER_BYTES, Order};

#[verus_verify]
pub const KEY_BYTES: usize = 32;
#[verus_verify]
pub const SIGNED_BYTES: usize = ORDER_BYTES + TAG_BYTES;

#[verus_verify]
pub const TAG_BYTES: usize = 32;
const BLOCK_BYTES: usize = 64;

verus! {

// The keyed hash, which the proof takes as given.
pub uninterp spec fn tag(key: Key, message: Seq<u8>) -> Seq<u8>;

#[verifier::external_body]
fn opaque(value: u8) -> (r: u8)
    ensures
        r == value,
{
    black_box(value)
}

#[cfg(verus_only)]
#[verifier::external_type_specification]
#[verifier::external_body]
#[allow(missing_debug_implementations)]
pub struct ExInputTooLarge(InputTooLarge);

} // verus!

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    Unproven,
    Malformed,
    Replayed,
}

#[cfg_attr(verus_only, verifier::external)]
impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unproven => "the order does not carry the key's tag",
            Self::Malformed => "the order is not one this version defines",
            Self::Replayed => "the order's sequence is not above the last one",
        })
    }
}

#[cfg_attr(verus_only, verifier::external)]
impl core::error::Error for Refusal {}

#[verus_verify]
#[cfg_attr(verus_only, verifier::allow(autoderive_clone_without_spec))]
#[derive(Clone)]
pub struct Key([u8; KEY_BYTES]);

#[cfg_attr(verus_only, verifier::external)]
impl fmt::Debug for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Key(..)")
    }
}

#[verus_verify]
impl Key {
    #[verus_spec]
    pub const fn new(bytes: [u8; KEY_BYTES]) -> Self {
        Self(bytes)
    }

    #[verus_verify(external_body)]
    #[verus_spec(r => ensures r matches Ok(made) ==> made@ == tag(*self, message@))]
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

#[cfg_attr(verus_only, verifier::external)]
impl Order {
    pub fn sign(self, key: &Key) -> Result<[u8; SIGNED_BYTES], InputTooLarge> {
        let mut signed = [0; SIGNED_BYTES];
        let (order, tag) = signed.split_at_mut(ORDER_BYTES);
        order.copy_from_slice(&self.encode());
        tag.copy_from_slice(&key.tag(order)?);
        Ok(signed)
    }
}

#[verus_verify]
#[derive(Debug)]
pub struct Verifier {
    key: Key,
    last: u64,
}

verus! {

impl Verifier {
    pub closed spec fn key(self) -> Key {
        self.key
    }

    pub closed spec fn last(self) -> u64 {
        self.last
    }

    pub const fn new(key: Key) -> (r: Self)
        ensures
            r.key() == key,
            r.last() == 0,
    {
        Self { key, last: 0 }
    }

    pub fn admit(&mut self, signed: &[u8; SIGNED_BYTES]) -> (r: Result<Order, Refusal>)
        ensures
            final(self).key() == old(self).key(),
            r is Err ==> *final(self) == *old(self),
            r matches Ok(order) ==> {
                &&& order.formed()
                &&& signed@ == order.wire() + tag(old(self).key(), order.wire())
                &&& order.sequence > old(self).last()
                &&& final(self).last() == order.sequence
            },
    {
        let mut bytes = [0u8; ORDER_BYTES];
        bytes.copy_from_slice(&signed[..ORDER_BYTES]);
        let Ok(tag) = self.key.tag(&bytes) else {
            return Err(Refusal::Unproven);
        };
        let mut difference = 0u8;
        for index in 0..TAG_BYTES
            invariant
                difference == 0 ==> forall|at: int|
                    0 <= at < index ==> tag@[at] == signed@[ORDER_BYTES + at],
        {
            let (ours, theirs) = (tag[index], signed[ORDER_BYTES + index]);
            proof {
                assert(difference | (ours ^ theirs) == 0 ==> difference == 0 && ours == theirs)
                    by (bit_vector);
            }
            difference = opaque(difference | (ours ^ theirs));
        }
        if difference != 0 {
            return Err(Refusal::Unproven);
        }
        let Some(order) = Order::decode(&bytes) else {
            return Err(Refusal::Malformed);
        };
        if order.sequence <= self.last {
            return Err(Refusal::Replayed);
        }
        self.last = order.sequence;
        assert(signed@ =~= bytes@ + tag@);
        Ok(order)
    }
}

} // verus!

#[cfg(test)]
mod tests {
    use super::wire::{Order, Verb};
    use super::{Key, Refusal, Verifier};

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
