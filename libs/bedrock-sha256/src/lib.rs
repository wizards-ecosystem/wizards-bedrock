#![no_std]
#![forbid(unsafe_code)]

const ROUND_CONSTANTS: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

const INITIAL_STATE: [u32; 8] = [
    0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
];

const BLOCK_SIZE: usize = 64;

type Compressor<const N: usize> = fn(&mut [[u32; 8]; N], &[[u8; BLOCK_SIZE]], &[u32; 64]);

#[derive(Clone, Copy, Debug)]
pub struct Accelerator {
    pub single: Compressor<1>,
    pub pair: Compressor<2>,
}

pub fn digest(data: &[u8]) -> [u8; 32] {
    digest_with(data, None)
}

pub fn digest_with(data: &[u8], accelerator: Option<Accelerator>) -> [u8; 32] {
    let mut hasher = Hasher::with_accelerator(accelerator);
    let byte_length = data.len() as u128;
    assert!(
        byte_length <= u128::from(u64::MAX / 8),
        "resident SHA-256 input exceeds the algorithm's length field"
    );
    hasher.bytes = byte_length as u64;
    hasher.absorb(data);
    hasher.finish()
}

#[derive(Debug)]
pub struct Hasher {
    state: [u32; 8],
    accelerator: Option<Accelerator>,
    buffer: [u8; BLOCK_SIZE],
    buffered: usize,
    bytes: u64,
}

impl Hasher {
    pub const fn new() -> Self {
        Self::with_accelerator(None)
    }

    pub const fn with_accelerator(accelerator: Option<Accelerator>) -> Self {
        Self {
            state: INITIAL_STATE,
            accelerator,
            buffer: [0; BLOCK_SIZE],
            buffered: 0,
            bytes: 0,
        }
    }

    fn count(&mut self, len: usize) -> Result<(), InputTooLarge> {
        let additional = u64::try_from(len).map_err(|_| InputTooLarge)?;
        self.bytes = self
            .bytes
            .checked_add(additional)
            .filter(|bytes| *bytes <= u64::MAX / 8)
            .ok_or(InputTooLarge)?;
        Ok(())
    }

    pub fn update(&mut self, data: &[u8]) -> Result<(), InputTooLarge> {
        self.count(data.len())?;
        self.absorb(data);
        Ok(())
    }

    pub fn update_chunk(&mut self, data: &[u8; 4096]) -> Result<[u8; 32], InputTooLarge> {
        if self.buffered != 0 {
            self.update(data)?;
            return Ok(digest_with(data, self.accelerator));
        }
        let mut chunk = Self::with_accelerator(self.accelerator);
        chunk.bytes = data.len() as u64;
        if self.bytes == 0 {
            self.update(data)?;
            chunk.state = self.state;
        } else {
            self.count(data.len())?;
            let mut states = [self.state, INITIAL_STATE];
            let blocks = data.as_chunks::<BLOCK_SIZE>().0;
            if let Some(accelerator) = self.accelerator {
                (accelerator.pair)(&mut states, blocks, &ROUND_CONSTANTS);
            } else {
                for block in blocks {
                    let schedule = expand(block);
                    rounds(&mut states[0], &schedule);
                    rounds(&mut states[1], &schedule);
                }
            }
            [self.state, chunk.state] = states;
        }
        Ok(chunk.finish())
    }

    pub const fn bytes(&self) -> u64 {
        self.bytes
    }

    fn absorb(&mut self, mut data: &[u8]) {
        if self.buffered != 0 {
            let copied = (BLOCK_SIZE - self.buffered).min(data.len());
            self.buffer[self.buffered..self.buffered + copied].copy_from_slice(&data[..copied]);
            self.buffered += copied;
            data = &data[copied..];
            if self.buffered != BLOCK_SIZE {
                return;
            }
            compress(&mut self.state, &self.buffer);
            self.buffered = 0;
        }

        let (blocks, remainder) = data.as_chunks::<BLOCK_SIZE>();
        if !blocks.is_empty()
            && let Some(accelerate) = self.accelerator
        {
            (accelerate.single)(
                core::array::from_mut(&mut self.state),
                blocks,
                &ROUND_CONSTANTS,
            );
        } else {
            for block in blocks {
                compress(&mut self.state, block);
            }
        }
        self.buffer[..remainder.len()].copy_from_slice(remainder);
        self.buffered = remainder.len();
    }

    pub fn finish(mut self) -> [u8; 32] {
        let mut final_block = [0u8; BLOCK_SIZE];
        final_block[..self.buffered].copy_from_slice(&self.buffer[..self.buffered]);
        final_block[self.buffered] = 0x80;

        let bits = self.bytes * 8;
        if self.buffered + 9 <= BLOCK_SIZE {
            final_block[BLOCK_SIZE - 8..].copy_from_slice(&bits.to_be_bytes());
            compress(&mut self.state, &final_block);
        } else {
            compress(&mut self.state, &final_block);
            let mut length_block = [0u8; BLOCK_SIZE];
            length_block[BLOCK_SIZE - 8..].copy_from_slice(&bits.to_be_bytes());
            compress(&mut self.state, &length_block);
        }

        let mut digest = [0u8; 32];
        for (chunk, word) in digest.chunks_exact_mut(4).zip(self.state) {
            chunk.copy_from_slice(&word.to_be_bytes());
        }
        digest
    }
}

impl Default for Hasher {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct InputTooLarge;

impl core::fmt::Display for InputTooLarge {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("input is too large for the SHA-256 length field")
    }
}

impl core::error::Error for InputTooLarge {}

fn compress(state: &mut [u32; 8], block: &[u8; BLOCK_SIZE]) {
    rounds(state, &expand(block));
}

fn expand(block: &[u8; BLOCK_SIZE]) -> [u32; 64] {
    let mut schedule = [0u32; 64];
    for (word, chunk) in schedule.iter_mut().zip(block.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*chunk);
    }
    for index in 16..64 {
        let s0 = rotate(schedule[index - 15], 7, 18, 3);
        let s1 = rotate(schedule[index - 2], 17, 19, 10);
        schedule[index] = schedule[index - 16]
            .wrapping_add(s0)
            .wrapping_add(schedule[index - 7])
            .wrapping_add(s1);
    }

    schedule
}

fn rounds(state: &mut [u32; 8], schedule: &[u32; 64]) {
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = *state;
    let rounds = schedule.as_chunks::<8>().0;
    let constants = ROUND_CONSTANTS.as_chunks::<8>().0;
    for (words, constants) in rounds.iter().zip(constants) {
        for i in 0..8 {
            let sigma1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let choose = (e & f) ^ (!e & g);
            let temp1 = h
                .wrapping_add(sigma1)
                .wrapping_add(choose)
                .wrapping_add(constants[i])
                .wrapping_add(words[i]);
            let sigma0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let majority = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = sigma0.wrapping_add(majority);

            h = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
    }

    for (slot, value) in state.iter_mut().zip([a, b, c, d, e, f, g, h]) {
        *slot = slot.wrapping_add(value);
    }
}

fn rotate(word: u32, first: u32, second: u32, shift: u32) -> u32 {
    word.rotate_right(first) ^ word.rotate_right(second) ^ (word >> shift)
}

#[cfg(test)]
mod tests {
    use super::{Hasher, digest};

    #[test]
    fn sha256_known_answers_and_stream_boundaries() {
        let vectors: &[(&[u8], [u8; 32])] = &[
            (
                b"",
                [
                    0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99,
                    0x6f, 0xb9, 0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95,
                    0x99, 0x1b, 0x78, 0x52, 0xb8, 0x55,
                ],
            ),
            (
                b"abc",
                [
                    0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea, 0x41, 0x41, 0x40, 0xde, 0x5d,
                    0xae, 0x22, 0x23, 0xb0, 0x03, 0x61, 0xa3, 0x96, 0x17, 0x7a, 0x9c, 0xb4, 0x10,
                    0xff, 0x61, 0xf2, 0x00, 0x15, 0xad,
                ],
            ),
            (
                b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq",
                [
                    0x24, 0x8d, 0x6a, 0x61, 0xd2, 0x06, 0x38, 0xb8, 0xe5, 0xc0, 0x26, 0x93, 0x0c,
                    0x3e, 0x60, 0x39, 0xa3, 0x3c, 0xe4, 0x59, 0x64, 0xff, 0x21, 0x67, 0xf6, 0xec,
                    0xed, 0xd4, 0x19, 0xdb, 0x06, 0xc1,
                ],
            ),
            (
                &[b'a'; 65],
                [
                    0x63, 0x53, 0x61, 0xc4, 0x8b, 0xb9, 0xea, 0xb1, 0x41, 0x98, 0xe7, 0x6e, 0xa8,
                    0xab, 0x7f, 0x1a, 0x41, 0x68, 0x5d, 0x6a, 0xd6, 0x2a, 0xa9, 0x14, 0x6d, 0x30,
                    0x1d, 0x4f, 0x17, 0xeb, 0x0a, 0xe0,
                ],
            ),
        ];
        for &(input, expected) in vectors {
            assert_eq!(digest(input), expected);
            for split in 0..=input.len() {
                let mut hasher = Hasher::new();
                hasher.update(&input[..split]).unwrap();
                hasher.update(&input[split..]).unwrap();
                assert_eq!(hasher.bytes(), input.len() as u64);
                assert_eq!(hasher.finish(), expected);
            }
        }
        let chunk = core::array::from_fn(|i| (i ^ (i >> 8)) as u8);
        let mut stream = Hasher::new();
        let mut reference = Hasher::new();
        for prefix in [0, 64, 1, 55, 7, 1] {
            stream.update(&chunk[..prefix]).unwrap();
            reference.update(&chunk[..prefix]).unwrap();
            assert_eq!(stream.update_chunk(&chunk).unwrap(), digest(&chunk));
            reference.update(&chunk).unwrap();
            assert_eq!(stream.bytes(), reference.bytes());
        }
        assert_eq!(stream.finish(), reference.finish());
    }
}
