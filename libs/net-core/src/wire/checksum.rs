use super::ipv4::{self, Protocol};

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub(super) struct Checksum {
    sum: u64,
    odd: bool,
}

impl Checksum {
    #[must_use]
    pub(super) fn pseudo_header(addresses: ipv4::Header, protocol: Protocol, length: u16) -> Self {
        Self::default()
            .add(&addresses.source.octets())
            .add(&addresses.destination.octets())
            .add(&[0, protocol as u8])
            .add(&length.to_be_bytes())
    }

    #[must_use]
    pub(super) fn add(mut self, mut bytes: &[u8]) -> Self {
        if self.odd
            && let Some((&low, rest)) = bytes.split_first()
        {
            self.sum = self.sum.wrapping_add(u64::from(low));
            self.odd = false;
            bytes = rest;
        }
        let (words, last) = bytes.as_chunks();
        for word in words {
            self.sum = self.sum.wrapping_add(u64::from(u16::from_be_bytes(*word)));
        }
        if let &[high] = last {
            self.sum = self.sum.wrapping_add(u64::from(high) << 8);
            self.odd = true;
        }
        self
    }

    // Zero over bytes that include their own correct checksum.
    pub(super) fn finish(self) -> u16 {
        let mut sum = self.sum;
        while sum > 0xffff {
            sum = (sum & 0xffff) + (sum >> 16);
        }
        !(sum as u16)
    }
}
