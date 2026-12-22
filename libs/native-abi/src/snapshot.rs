use crate::{entry, ring, timepage};

pub const IDENTITY_BYTES: usize = 16;
// The stream ends with the SHA-256 of all before it.
pub const DIGEST_BYTES: usize = 32;

const MAGIC: [u8; 4] = *b"WZSN";
const VERSION: u32 = 1;
const WHOLE: [u8; IDENTITY_BYTES] = [0; IDENTITY_BYTES];

const PREFIX_BYTES: usize = 20;
const FEATURE_WORDS: usize = 11;

// What a program or an image depends on in the processor it ran on.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Processor {
    // The cache colours that a frame grant counts in.
    pub colours: u32,
    // The enabled extended-state components, as `XCR0` names them.
    pub components: u64,
    // `ECX` and `EDX` of `CPUID` leaf 1, `EBX` to `EDX` of leaf 7, `EAX` to `EDX` of its sub-leaf 1,
    // and `ECX` and `EDX` of leaf 0x8000_0001.
    pub features: [u32; FEATURE_WORDS],
}

// What an exported snapshot starts with. The kernel's own form of the image follows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    // The snapshot whose pages the stream leaves out, if it is an increment.
    pub base: Option<[u8; IDENTITY_BYTES]>,
    pub identity: [u8; IDENTITY_BYTES],
    pub processor: Processor,
}

impl Header {
    pub const BYTES: usize = 64 + FEATURE_WORDS * 4;

    pub fn encode(&self) -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        bytes[..PREFIX_BYTES].copy_from_slice(&Self::prefix());
        bytes[20..36].copy_from_slice(&self.base.unwrap_or(WHOLE));
        bytes[36..52].copy_from_slice(&self.identity);
        bytes[52..56].copy_from_slice(&self.processor.colours.to_le_bytes());
        bytes[56..64].copy_from_slice(&self.processor.components.to_le_bytes());
        for (into, word) in bytes[64..].chunks_exact_mut(4).zip(self.processor.features) {
            into.copy_from_slice(&word.to_le_bytes());
        }
        bytes
    }

    // `None` for a stream of another version of the format, the ring, the entry block or the time page.
    pub fn decode(bytes: &[u8; Self::BYTES]) -> Option<Self> {
        let (prefix, rest) = bytes.split_first_chunk::<PREFIX_BYTES>()?;
        let (base, rest) = rest.split_first_chunk::<IDENTITY_BYTES>()?;
        let (identity, rest) = rest.split_first_chunk::<IDENTITY_BYTES>()?;
        let (colours, rest) = rest.split_first_chunk()?;
        let (components, rest) = rest.split_first_chunk()?;
        let (features, _) = rest.as_chunks();
        let header = Self {
            base: (*base != WHOLE).then_some(*base),
            identity: *identity,
            processor: Processor {
                colours: u32::from_le_bytes(*colours),
                components: u64::from_le_bytes(*components),
                features: <&[_; FEATURE_WORDS]>::try_from(features)
                    .ok()?
                    .map(u32::from_le_bytes),
            },
        };
        (*prefix == Self::prefix() && header.identity != WHOLE).then_some(header)
    }

    fn prefix() -> [u8; PREFIX_BYTES] {
        let mut bytes = [0; PREFIX_BYTES];
        bytes[..4].copy_from_slice(&MAGIC);
        bytes[4..8].copy_from_slice(&VERSION.to_le_bytes());
        bytes[8..12].copy_from_slice(&ring::VERSION.to_le_bytes());
        bytes[12..16].copy_from_slice(&(entry::VERSION as u32).to_le_bytes());
        bytes[16..].copy_from_slice(&timepage::VERSION.to_le_bytes());
        bytes
    }
}

// The byte before each page of the image.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Page {
    Zero = 0,
    // Its bytes follow.
    Literal = 1,
    // The page the base has at the same address of the same process.
    Base = 2,
}

impl Page {
    pub const fn from_tag(tag: u8) -> Option<Self> {
        Some(match tag {
            0 => Self::Zero,
            1 => Self::Literal,
            2 => Self::Base,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_header_reads_back_and_every_other_prefix_is_refused() {
        for base in [None, Some([7; IDENTITY_BYTES])] {
            let header = Header {
                base,
                identity: [9; IDENTITY_BYTES],
                processor: Processor {
                    colours: 16,
                    components: 7,
                    features: core::array::from_fn(|word| word as u32 + 1),
                },
            };
            let bytes = header.encode();
            assert_eq!(Header::decode(&bytes), Some(header));
            for at in 0..PREFIX_BYTES {
                for bit in 0..u8::BITS {
                    let mut other = bytes;
                    other[at] ^= 1 << bit;
                    assert_eq!(Header::decode(&other), None);
                }
            }
            let mut unnamed = bytes;
            unnamed[36..52].fill(0);
            assert_eq!(Header::decode(&unnamed), None);
        }
        for tag in 0..=u8::MAX {
            assert_eq!(
                Page::from_tag(tag).map(|page| page as u8),
                (tag <= 2).then_some(tag)
            );
        }
    }
}
