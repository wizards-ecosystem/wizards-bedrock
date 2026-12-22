use crate::{entry, ring};

pub const IDENTITY_BYTES: usize = 16;
// The stream ends with the SHA-256 of all before it.
pub const DIGEST_BYTES: usize = 32;

const MAGIC: [u8; 4] = *b"WZSN";
const VERSION: u32 = 1;
const WHOLE: [u8; IDENTITY_BYTES] = [0; IDENTITY_BYTES];

// What an exported snapshot starts with. The kernel's own form of the image follows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Header {
    // The snapshot whose pages the stream leaves out, if it is an increment.
    pub base: Option<[u8; IDENTITY_BYTES]>,
    pub identity: [u8; IDENTITY_BYTES],
}

impl Header {
    pub const BYTES: usize = 48;

    pub fn encode(&self) -> [u8; Self::BYTES] {
        let mut bytes = Self::prefix();
        bytes[16..32].copy_from_slice(&self.base.unwrap_or(WHOLE));
        bytes[32..].copy_from_slice(&self.identity);
        bytes
    }

    // `None` for a stream of another version of the format, the ring or the entry block.
    pub fn decode(bytes: &[u8; Self::BYTES]) -> Option<Self> {
        let (prefix, identities) = bytes.split_first_chunk::<16>()?;
        let (base, identity) = identities.split_first_chunk::<IDENTITY_BYTES>()?;
        let header = Self {
            base: (*base != WHOLE).then_some(*base),
            identity: identity.try_into().ok()?,
        };
        (prefix[..] == Self::prefix()[..16] && header.identity != WHOLE).then_some(header)
    }

    fn prefix() -> [u8; Self::BYTES] {
        let mut bytes = [0; Self::BYTES];
        bytes[..4].copy_from_slice(&MAGIC);
        bytes[4..8].copy_from_slice(&VERSION.to_le_bytes());
        bytes[8..12].copy_from_slice(&ring::VERSION.to_le_bytes());
        bytes[12..16].copy_from_slice(&(entry::VERSION as u32).to_le_bytes());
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
            };
            let bytes = header.encode();
            assert_eq!(Header::decode(&bytes), Some(header));
            for at in 0..16 {
                for bit in 0..u8::BITS {
                    let mut other = bytes;
                    other[at] ^= 1 << bit;
                    assert_eq!(Header::decode(&other), None);
                }
            }
            let mut unnamed = bytes;
            unnamed[32..].fill(0);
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
