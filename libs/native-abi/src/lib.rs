#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![cfg_attr(
    not(test),
    deny(clippy::expect_used, clippy::panic, clippy::unwrap_used)
)]

pub mod guest;
pub mod metrics;
pub mod policy;
pub mod replay;
mod rights;
pub mod ring;
pub mod snapshot;
pub mod timepage;

pub use rights::Rights;

pub const PAGE_BYTES: usize = 4096;

// The interrupt vector of the call gate, ring 3's one way into the kernel.
pub const GATE_VECTOR: u8 = 0x80;

pub mod limits {
    // Registered buffers per process; index 0 is the data page.
    pub const BUFFERS: u32 = 16;
    // Mapping records per address space, the kernel's own placements included.
    pub const SPACE_RECORDS: u32 = 64;
    // Slots through which other worlds map one shareable memory object, prepaid by its creator.
    pub const MAPPERS: u32 = 64;
    // Bytes of an `OpenAt` path, far below a page, because the kernel copies it onto its stack.
    pub const PATH_BYTES: usize = 256;
    // Components of a path, fixed so the length of an argument cannot set the resolver's work.
    pub const PATH_DEPTH: usize = 16;
    // Bytes of one component; longer is refused rather than truncated, which would find another file.
    pub const NAME_BYTES: usize = 255;
    // Bytes one `Read` returns at most; a larger request gets a short read.
    pub const READ_BYTES: usize = 512;
    // The kernel's placements stay above the first 4 GiB, where position-dependent images link.
    pub const PLACEMENT_START: u64 = 0x0000_0001_0000_0000;
    // The end of what `Map` accepts: the last canonical user page stays unmapped, since a trap
    // saving a RIP at the user end would fault on return.
    pub const USER_MAPPING_END: u64 = 0x0000_7FFF_FFFF_F000;
    // Bytes and moved handles of one channel message, and the span of its descriptor.
    pub const MESSAGE_BYTES: u32 = 2048;
    pub const MESSAGE_HANDLES: u32 = 16;
    // Processors a trace can have a ring for.
    pub const TRACE_RINGS: u32 = 16;
    pub const MESSAGE_SPAN: usize = super::message::BYTES_AT + MESSAGE_BYTES as usize;
    // Pending `Wait`s on one process, prepaid in its observation.
    pub const OBSERVERS: u32 = 4;
}

pub mod address {
    // The flat loader's link and map address.
    pub const LOADER: u64 = 0x0020_0000;
}

// The message descriptor `ChannelWrite` reads and `ChannelRead` fills, 8-byte aligned.
pub mod message {
    pub const VERSION: u32 = 1;
    pub const VERSION_AT: usize = 0;
    pub const FLAGS_AT: usize = 4;
    // Written back on a cancelled or timed-out call the server had already received.
    pub const DELIVERED: u32 = 1 << 0;
    // Written back by `ReplyReceive` when its reply was refused; its receive still ran.
    pub const REPLY_REFUSED: u32 = 1 << 1;
    pub const BYTES: usize = 8;
    pub const HANDLES: usize = 12;
    pub const BYTE_CAPACITY: usize = 16;
    pub const HANDLE_CAPACITY: usize = 20;
    pub const REPLY: usize = 24;
    // Each entry is a handle `u64`, its rights `u32` and a reserved `u32`.
    pub const ENTRIES_AT: usize = 32;
    pub const ENTRY_BYTES: usize = 16;
    pub const BYTES_AT: usize = ENTRIES_AT + super::limits::MESSAGE_HANDLES as usize * ENTRY_BYTES;
}

pub mod directory {
    pub const BYTES: usize = 512;
    pub const CURSOR_BYTES: usize = 16;
    pub const COOKIE_BYTES: usize = 32;
    pub const FLAGS_AT: usize = COOKIE_BYTES;
    pub const COUNT_AT: usize = FLAGS_AT + 1;
    pub const ENTRIES_AT: usize = COUNT_AT + 3;
    pub const END: u8 = 1;
    pub const IS_DIRECTORY: u8 = 1;
}

pub const CONSOLE_BYTES: usize = 256;

// The world descriptor `WorldCreate` reads from a buffer, 8-byte aligned.
pub mod world {
    pub const VERSION: u32 = 3;
    pub const BYTES: usize = 48;

    pub mod offset {
        pub const VERSION: usize = 0;
        pub const FRAMES_PER_COLOUR: usize = 4;
        // 0 asks for the parent's mask.
        pub const COLOUR_MASK: usize = 8;
        pub const DESCENDANTS: usize = 16;
        pub const THREADS: usize = 20;
        pub const HANDLES: usize = 24;
        pub const FLAGS: usize = 28;
        // A `u64`; 0 asks for the parent's precision, and a finer one is refused.
        pub const PRECISION_NS: usize = 32;
        // Pages taken from the caller's code quota for the child's whole life; the rest is zero.
        pub const CODE_PAGES: usize = 40;
        pub const RESERVED: usize = 44;
    }

    pub mod flags {
        // Grants the raw time right, which only a world holding it may pass on.
        pub const RAW_TIME: u32 = 1;
    }
}

// The spawn descriptor `ProcessSpawn` reads once from a buffer, 8-byte aligned.
pub mod spawn {
    pub const VERSION: u32 = 1;
    pub const BYTES: usize = 64;

    pub mod offset {
        pub const VERSION: usize = 0;
        pub const FLAGS: usize = 4;
        // 0 names the caller's own world.
        pub const WORLD: usize = 8;
        pub const SPACE: usize = 16;
        pub const ENTRY: usize = 24;
        pub const STACK_TOP: usize = 32;
        pub const ARGUMENT: usize = 40;
        pub const OPERAND: usize = 48;
        pub const BOOTSTRAP: usize = 56;
    }
}

// How a waited process ended: `Wait` answers the detail as its value and the kind as its extra.
pub mod wait {
    // The detail is the exit status.
    pub const EXITED: u64 = 1;
    // The detail is the fault vector.
    pub const FAULTED: u64 = 2;
    pub const KILLED: u64 = 3;
}

// The payload of the first message in a process's bootstrap endpoint.
pub mod bootstrap {
    pub const MAGIC: u32 = 0x5342_5A57;
    // A reader refuses another major and ignores a larger minor.
    pub const MAJOR: u16 = 1;
    pub const MINOR: u16 = 4;
    pub const HEADER_BYTES: usize = 32;
    pub const ROLE_BYTES: usize = 4;
    pub const IMAGE_SIZE_BYTES: usize = size_of::<u64>();

    pub mod offset {
        pub const MAGIC: usize = 0;
        pub const MAJOR: usize = 4;
        pub const MINOR: usize = 6;
        pub const TOTAL: usize = 8;
        pub const ROLES: usize = 12;
        pub const ROLE_COUNT: usize = 14;
        // NUL-separated UTF-8.
        pub const ARGUMENTS: usize = 16;
        pub const ARGUMENTS_LENGTH: usize = 20;
        pub const FLAGS: usize = 24;
    }

    pub mod role {
        pub const PARENT: u16 = 1;
        pub const ROOT_DIRECTORY: u16 = 2;
        pub const CONSOLE: u16 = 3;
        pub const INPUT: u16 = 4;
        // The n-th image role is named by the n-th argument.
        pub const IMAGE: u16 = 5;
        pub const WORLD: u16 = 6;
        pub const CODE_QUOTA: u16 = 7;
        pub const IMAGE_STORE: u16 = 8;
        pub const STORED_IMAGE: u16 = 9;
        pub const CRASH_LOG: u16 = 10;
        pub const TRACE: u16 = 11;
    }

    pub fn encode(
        roles: &[u16],
        arguments: &[&[u8]],
        image_sizes: &[u64],
        out: &mut [u8],
    ) -> Option<usize> {
        let roles_at = HEADER_BYTES;
        let sizes_at = roles_at.checked_add(roles.len().checked_mul(ROLE_BYTES)?)?;
        let arguments_at =
            sizes_at.checked_add(image_sizes.len().checked_mul(IMAGE_SIZE_BYTES)?)?;
        let length = arguments
            .iter()
            .try_fold(0usize, |sum, argument| sum.checked_add(argument.len() + 1))?;
        let total = arguments_at.checked_add(length)?;
        let out = out.get_mut(..total)?;
        out.fill(0);
        let put = |out: &mut [u8], at: usize, bytes: &[u8]| {
            out[at..at + bytes.len()].copy_from_slice(bytes);
        };
        put(out, offset::MAGIC, &MAGIC.to_le_bytes());
        put(out, offset::MAJOR, &MAJOR.to_le_bytes());
        put(out, offset::MINOR, &MINOR.to_le_bytes());
        put(
            out,
            offset::TOTAL,
            &u32::try_from(total).ok()?.to_le_bytes(),
        );
        put(
            out,
            offset::ROLES,
            &u16::try_from(roles_at).ok()?.to_le_bytes(),
        );
        put(
            out,
            offset::ROLE_COUNT,
            &u16::try_from(roles.len()).ok()?.to_le_bytes(),
        );
        put(
            out,
            offset::ARGUMENTS,
            &u32::try_from(arguments_at).ok()?.to_le_bytes(),
        );
        put(
            out,
            offset::ARGUMENTS_LENGTH,
            &u32::try_from(length).ok()?.to_le_bytes(),
        );
        for (index, kind) in roles.iter().enumerate() {
            let at = roles_at + index * ROLE_BYTES;
            put(out, at, &kind.to_le_bytes());
            put(out, at + 2, &u16::try_from(index).ok()?.to_le_bytes());
        }
        for (index, size) in image_sizes.iter().enumerate() {
            put(
                out,
                sizes_at + index * IMAGE_SIZE_BYTES,
                &size.to_le_bytes(),
            );
        }
        let mut at = arguments_at;
        for argument in arguments {
            put(out, at, argument);
            at += argument.len() + 1;
        }
        Some(total)
    }
}

// The object of a `CRASH_LOG` role: the text's byte count as a little-endian `u64`, then an
// earlier boot's panic on one line of printable ASCII and a line for each trace record it kept.
pub mod crash_log {
    pub const TEXT_AT: usize = size_of::<u64>();
}

pub mod entry {
    pub const VERSION: u64 = 4;

    pub const BYTES: usize = 64;

    pub mod offset {
        pub const VERSION: usize = 0;
        pub const ARGUMENT: usize = 8;
        pub const BOOTSTRAP_HANDLE: usize = 16;
        pub const OPERAND: usize = 24;
        // Where the kernel placed this process's ring, buffer 0 and the time page.
        pub const RING: usize = 32;
        pub const BUFFER: usize = 40;
        pub const TIME: usize = 48;
    }
}

// The witness program's contract with the kernel that launches it and the gate that reads its exit.
pub mod witness {
    pub const AGREED: u64 = 0;
    pub const LOADER_AGREED: u64 = 0x4c4f_4144;
    const LOADER_ERROR: u64 = 0x4c46;

    pub const fn loader_failure(detail: u64) -> u64 {
        (LOADER_ERROR << 48) | (detail & ((1 << 48) - 1))
    }

    pub fn failed_loader(status: u64) -> Option<u64> {
        (status >> 48 == LOADER_ERROR).then_some(status & ((1 << 48) - 1))
    }
    pub const SUPERVISOR_AGREED: u64 = 0x5355_5052;
    pub const SUPERVISOR_BLOCK_RESTART_AGREED: u64 = 0x5355_424c;
    pub const SUPERVISOR_NO_DIRECTORY: u64 = 0x5355_504e;

    pub mod boxes;
    pub mod durable;
    pub mod echoed;
    pub mod replayed;
    pub mod takeover;

    pub mod network {
        pub const DRIVER_AGREED: u64 = 0x4e45_5444;
        pub const SUPERVISOR_AGREED: u64 = 0x4e45_5453;
        pub const ROUNDS: usize = 2;
        pub const BATCH: usize = 32;
        pub const FRAME_BYTES: usize = 64;
        pub const LANES: usize = 4;
        pub const WARMUP: usize = 16;
        pub const SAMPLES: usize = 256;
        pub const FENCED_START: usize = WARMUP + SAMPLES;
        pub const RECONNECT: usize = FENCED_START * 2;
        pub const WORKER: u64 = 0x4e00;
        const TAG: u64 = 0x4e42;
        const TIME_MASK: u64 = (1 << 48) - 1;
        const ETHERTYPE: [u8; 2] = [0x88, 0xb5];
        const MEMBER_AT: usize = 15;

        pub fn is_witness_frame(frame: &[u8]) -> bool {
            frame.get(12..14) == Some(ETHERTYPE.as_slice())
        }

        pub fn frame(round: usize, member: usize, reply: bool) -> [u8; FRAME_BYTES] {
            let mut bytes =
                core::array::from_fn(|offset| (offset * 11 + round * 23 + member * 19) as u8);
            bytes[..6].fill(0xff);
            bytes[6..12].copy_from_slice(&[2, 0, 0, 0, 0, 1 + u8::from(reply)]);
            bytes[12..14].copy_from_slice(&ETHERTYPE);
            bytes[14] = round as u8;
            bytes[MEMBER_AT] = member as u8;
            bytes
        }

        pub fn shard_frame(
            round: usize,
            shard: usize,
            member: usize,
            reply: bool,
        ) -> [u8; FRAME_BYTES] {
            let mut bytes = frame(round, member, reply);
            bytes[16] = shard as u8;
            bytes[17..21].copy_from_slice(&(round as u32).to_le_bytes());
            bytes
        }

        #[derive(Debug)]
        pub struct Replies {
            round: usize,
            shard: usize,
            received: u32,
        }

        impl Replies {
            pub const fn new(round: usize, shard: usize) -> Self {
                Self {
                    round,
                    shard,
                    received: 0,
                }
            }

            pub fn accept(&mut self, frame: &[u8]) -> bool {
                let Some(&member) = frame.get(MEMBER_AT) else {
                    return false;
                };
                let member = usize::from(member);
                if member >= BATCH || frame != shard_frame(self.round, self.shard, member, true) {
                    return false;
                }
                let previous = self.received;
                self.received |= 1 << member;
                self.received != previous
            }
        }

        pub fn encode_sample(elapsed: u64) -> Option<u64> {
            (elapsed > 0 && elapsed <= TIME_MASK).then_some((TAG << 48) | elapsed)
        }

        pub fn decode_sample(code: u64) -> Option<u64> {
            let elapsed = code & TIME_MASK;
            (code >> 48 == TAG && elapsed > 0).then_some(elapsed)
        }

        #[cfg(test)]
        mod tests {
            use super::{Replies, shard_frame};

            #[test]
            fn replies_validate_every_frame_regardless_of_receive_order() {
                let mut replies = Replies::new(141, 3);
                let second = shard_frame(141, 3, 1, true);
                assert!(replies.accept(&second));
                assert!(!replies.accept(&second));
                assert!(!replies.accept(&shard_frame(141, 2, 0, true)));
                assert!(!replies.accept(&shard_frame(140, 3, 0, true)));
                let mut damaged = shard_frame(141, 3, 0, true);
                damaged[30] ^= 1;
                assert!(!replies.accept(&damaged));
                assert!(replies.accept(&shard_frame(141, 3, 0, true)));
            }
        }
    }

    pub mod e1000e {
        pub const GENERATIONS: usize = 4;
        pub const WARMUP: usize = 8;
        pub const MEASURED: usize = 512;
        pub const BATCHES_PER_CPU: usize = WARMUP + MEASURED;
        pub const FENCED_START: usize = GENERATIONS * BATCHES_PER_CPU;
        pub const TOTAL_BATCHES: usize = 2 * FENCED_START;
        pub const WORKER: u64 = 0x4531_3030_3045_0000;
        const SAMPLE_TAG: u64 = 0x45;
        const NANOS_MASK: u64 = (1 << 48) - 1;

        pub fn frame(
            batch: usize,
            member: usize,
            reply: bool,
        ) -> [u8; super::network::FRAME_BYTES] {
            let mut frame = super::network::frame(batch, member, reply);
            frame[16..18].copy_from_slice(&(batch as u16).to_le_bytes());
            frame
        }

        pub fn encode_sample(cpu: usize, elapsed_ns: u64) -> Option<u64> {
            (cpu < GENERATIONS && elapsed_ns > 0 && elapsed_ns <= NANOS_MASK)
                .then_some(SAMPLE_TAG << 56 | (cpu as u64) << 48 | elapsed_ns)
        }

        pub fn decode_sample(status: u64) -> Option<(usize, u64)> {
            let cpu = ((status >> 48) & 0xff) as usize;
            let elapsed = status & NANOS_MASK;
            (status >> 56 == SAMPLE_TAG && cpu < GENERATIONS && elapsed != 0)
                .then_some((cpu, elapsed))
        }
    }

    pub mod nvme {
        pub const DRIVER_AGREED: u64 = 0x4e56_4d44;
        pub const WORKER: u64 = 0x5600;
        pub const LANES: usize = 4;
        pub const BATCH: usize = 32;
        pub const WARMUP_ROUNDS: usize = 128;
        pub const ROUNDS: usize = 2048;

        pub const fn start(lane: usize) -> u64 {
            124 + (lane * (BATCH + 1)) as u64
        }

        pub fn verify(
            first: u64,
            bytes: u32,
            mut read: impl FnMut(usize, usize, &mut [u8]) -> bool,
        ) -> bool {
            matches!(bytes, 512 | 4096)
                && (0..BATCH).all(|i| {
                    let mut ends = [0; 2];
                    read(i, 0, &mut ends[..1])
                        && read(i, bytes as usize - 1, &mut ends[1..])
                        && ends == [(first + i as u64) as u8; 2]
                })
        }
    }

    pub mod block_bench {
        pub const LANES: usize = 4;
        pub const WARMUP_ROUNDS: usize = 128;
        pub const ROUNDS: usize = 2048;
        const TAG: u64 = 0x4242;
        const TIME_MASK: u64 = (1 << 48) - 1;

        pub fn encode(elapsed_ns: u64) -> Option<u64> {
            (elapsed_ns > 0 && elapsed_ns <= TIME_MASK).then_some((TAG << 48) | elapsed_ns)
        }

        pub fn decode(status: u64) -> Option<u64> {
            let time = status & TIME_MASK;
            (status >> 48 == TAG && time > 0).then_some(time)
        }
    }

    pub mod block_write {
        use core::num::NonZeroU64;

        use crate::replay::{self, Kind, Record};

        const SAMPLE_BITS: usize = 9;
        const REPORT_SHIFT: usize = 32 + SAMPLE_BITS * RECOVERIES;
        const REPORT: u64 = 0b01101 << REPORT_SHIFT;
        pub const MAX_SAMPLE_MS: u16 = (1 << SAMPLE_BITS) - 1;
        pub const RECOVERIES: usize = 3;
        pub const DISK_SECTORS: u64 = 2048;
        pub const FIRST_SECTOR: u64 = 32;
        pub const FIRST_RECEIPT_SECTOR: u64 = FIRST_SECTOR - 2;
        pub const CONTROL_SECTOR: u64 = FIRST_RECEIPT_SECTOR - 1;
        pub const PAUSE_REPLACEMENT: [u8; SECTOR_BYTES] = [0xA7; SECTOR_BYTES];
        pub const BATCH: usize = 4;
        pub const SECTOR_BYTES: usize = 512;
        pub const DISK_BATCHES: u16 = ((DISK_SECTORS - FIRST_SECTOR) / BATCH as u64) as u16;

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct Recovery {
            pub resumed: u16,
            pub batches: u16,
            pub milliseconds: [u16; RECOVERIES],
        }

        impl Recovery {
            pub fn encode(self) -> u64 {
                self.milliseconds.into_iter().enumerate().fold(
                    REPORT | (u64::from(self.resumed) << 16) | u64::from(self.batches),
                    |bits, (index, sample)| {
                        bits | (u64::from(sample.min(MAX_SAMPLE_MS)) << (32 + index * SAMPLE_BITS))
                    },
                )
            }

            pub fn decode(bits: u64) -> Option<Self> {
                if bits >> REPORT_SHIFT != REPORT >> REPORT_SHIFT {
                    return None;
                }
                let batches = bits as u16;
                let resumed = (bits >> 16) as u16;
                let committed = batches.checked_sub(resumed)?;
                let milliseconds = core::array::from_fn(|index| {
                    (bits >> (32 + index * SAMPLE_BITS)) as u16 & MAX_SAMPLE_MS
                });
                (usize::from(committed) > RECOVERIES).then_some(Self {
                    resumed,
                    batches,
                    milliseconds,
                })
            }
        }

        pub fn sector(batch: u16, member: usize) -> u64 {
            FIRST_SECTOR
                + u64::from(batch.wrapping_sub(1) % DISK_BATCHES) * BATCH as u64
                + member as u64
        }

        pub fn payload(batch: u16, member: usize) -> [u8; SECTOR_BYTES] {
            let word = ((u32::from(batch) << 8) | (member as u32 + 0x41)).to_le_bytes();
            let mut bytes = [0; SECTOR_BYTES];
            for chunk in bytes.as_chunks_mut::<4>().0 {
                *chunk = word;
            }
            bytes
        }

        pub fn receipt_sector(batch: u16) -> u64 {
            FIRST_RECEIPT_SECTOR + u64::from(batch % 2)
        }

        const LEGACY_MAGIC: [u8; 6] = *b"WBRC01";
        const RECORD_BYTES: usize = 32;
        const PAYLOAD_END: usize = replay::HEADER_BYTES + size_of::<u64>();

        pub fn receipt(batch: u16) -> Option<[u8; SECTOR_BYTES]> {
            let mut record = [0; RECORD_BYTES];
            Record {
                kind: Kind::BlockCommit,
                sequence: NonZeroU64::new(u64::from(batch))?,
                payload: &digest(batch),
            }
            .write(&mut record[..PAYLOAD_END])?;
            let mut bytes = [0; SECTOR_BYTES];
            for chunk in bytes.as_chunks_mut::<RECORD_BYTES>().0 {
                *chunk = record;
            }
            Some(bytes)
        }

        pub fn decode_receipt(lba: u64, bytes: &[u8; SECTOR_BYTES]) -> Option<u16> {
            if bytes.starts_with(&LEGACY_MAGIC) {
                let batch = u16::from_le_bytes([bytes[6], bytes[7]]);
                let digest = digest(batch);
                return (batch != 0
                    && lba == receipt_sector(batch)
                    && bytes.as_chunks::<16>().0.iter().all(|chunk| {
                        chunk[..6] == LEGACY_MAGIC
                            && chunk[6..8] == batch.to_le_bytes()
                            && chunk[8..] == digest
                    }))
                .then_some(batch);
            }
            let record = Record::read(&bytes[..PAYLOAD_END])?;
            let batch = u16::try_from(record.sequence.get()).ok()?;
            (record.kind == Kind::BlockCommit
                && lba == receipt_sector(batch)
                && bytes[PAYLOAD_END..RECORD_BYTES]
                    .iter()
                    .all(|&byte| byte == 0)
                && record.payload == digest(batch)
                && bytes
                    .as_chunks::<RECORD_BYTES>()
                    .0
                    .iter()
                    .all(|chunk| chunk.as_slice() == &bytes[..RECORD_BYTES]))
            .then_some(batch)
        }

        fn digest(batch: u16) -> [u8; size_of::<u64>()] {
            let mut digest = 0xcbf2_9ce4_8422_2325u64;
            for member in 0..BATCH {
                for byte in sector(batch, member)
                    .to_le_bytes()
                    .into_iter()
                    .chain(payload(batch, member))
                {
                    digest = (digest ^ u64::from(byte)).wrapping_mul(0x100_0000_01b3);
                }
            }
            digest.to_le_bytes()
        }
    }

    // Far above any call the kernel serves, so adding a call cannot make this one real.
    pub const UNSERVED_CALL: u64 = 0x0BAD_0BAD;

    // The memory-refusals behaviour maps and unmaps one page at this many fresh table spans.
    pub const FRESH_MAPS: u64 = 64;

    // VMware's backdoor magic, which a refused probe leaves in `rax` for the fault record.
    pub const BACKDOOR_MAGIC: u64 = 0x564D_5868;

    // Entry-block arguments that pick a behaviour.
    pub mod behaviour {
        pub const ECHO: u64 = 0;
        pub const FAULT: u64 = 1;
        pub const PROBE: u64 = 2;
        pub const DUPLICATE: u64 = 3;
        pub const INVALID_RETURN_STACK: u64 = 6;
        pub const INVALID_RETURN_FLAGS: u64 = 7;
        pub const READ_COUNTER: u64 = 8;
        pub const READ_KERNEL: u64 = 9;
        pub const RING_WAIT: u64 = 10;
        pub const THREAD_BASE: u64 = 11;
        pub const SYSCALL: u64 = 12;
        pub const MEMORY: u64 = 13;
        pub const BACKDOOR: u64 = 14;
        pub const CHANNELS: u64 = 15;
        pub const CALLS: u64 = 16;
        pub const SERVED: u64 = 17;
        pub const CALL_ECHO: u64 = 18;
        pub const SUPERVISOR: u64 = 19;
        pub const TERMINAL: u64 = 20;
        pub const HANDOFF_SOURCE: u64 = 21;
        pub const HANDOFF_SUCCESSOR: u64 = 22;
        pub const BLOCK_PENDING: u64 = 23;
        pub const BLOCK_REPLAY: u64 = 24;
        pub const SUPERVISOR_BLOCK_BENCH: u64 = 25;
        pub const BLOCK_BENCH: u64 = 26;
        pub const SUPERVISOR_NETWORK: u64 = 27;
        pub const SUPERVISOR_NET_BENCH: u64 = 47;
        pub const NETWORK: u64 = 28;
        pub const TMPFS: u64 = 42;
        pub const SUPERVISOR_NVME: u64 = 48;
        pub const NVME_DRIVER: u64 = 49;
        pub const SUPERVISOR_E1000E: u64 = 43;
        pub const E1000E: u64 = 44;
        pub const STORED_IMAGE: u64 = 50;
        pub const PRIVATE_PAGE: u64 = 51;
        pub const CHECKPOINT: u64 = 52;
        pub const EVENT_RAISER: u64 = 53;
        pub const SUPERVISOR_CRASH_LOG: u64 = 54;
        pub const POLICED: u64 = 70;
        pub const RECORDED: u64 = 90;
        pub const STEADY: u64 = 91;
        pub const FLAKY: u64 = 92;
        pub const CONVERSING: u64 = 93;
        pub const WANDERING: u64 = 94;
        pub const CALLING: u64 = 95;
        pub const STRAYING: u64 = 96;
        pub const METERED: u64 = 100;
        pub const TRACE_EXPORTER: u64 = 101;

        pub const fn is_supervisor(behaviour: u64) -> bool {
            matches!(
                behaviour,
                SUPERVISOR
                    | SUPERVISOR_BLOCK_BENCH
                    | SUPERVISOR_E1000E
                    | SUPERVISOR_NVME
                    | SUPERVISOR_NETWORK
                    | SUPERVISOR_NET_BENCH
                    | SUPERVISOR_CRASH_LOG
            )
        }
    }

    // The supervisor's status after it read a crash log: a tag over the start of the text's SHA-256.
    pub mod crash_log {
        const TAG: u64 = 0x4352;

        pub const fn agreed(digest: &[u8; 32]) -> u64 {
            let [a, b, c, d, e, f, ..] = *digest;
            (TAG << 48) | u64::from_be_bytes([0, 0, a, b, c, d, e, f])
        }

        pub const fn is_agreed(status: u64) -> bool {
            status >> 48 == TAG
        }
    }

    pub mod image_store {
        pub const DATA_BYTES: usize = 4096 + 17;
        pub const DATA_BYTE: u8 = 0x62;
        pub const DATA_DIGEST: [u8; 32] = [
            0x55, 0x78, 0x39, 0xd3, 0x40, 0x8d, 0x80, 0x92, 0x23, 0xdb, 0x06, 0xa8, 0x0b, 0x80,
            0x33, 0x69, 0x5b, 0x27, 0xf6, 0xf2, 0x44, 0x89, 0xf0, 0x22, 0xac, 0xb9, 0x11, 0x66,
            0x05, 0xfb, 0xec, 0x82,
        ];
        pub const SUPERVISOR_AGREED: u64 = 0x5354_4f52;
    }

    // `SERVED` exits with its draw and this bit, so no failure status can pass for one.
    pub const DRAWN: u64 = 1 << 63;

    // The operand of `CHANNELS`: the half a witness runs.
    pub mod channels {
        pub const WRITER: u64 = 0;
        pub const READER: u64 = 1;
    }

    // The operand of `CALLS` and `CALL_ECHO`: the half a witness runs.
    pub mod calls {
        pub const SERVER: u64 = 0;
        pub const CLIENT: u64 = 1;
    }
}

pub mod error {
    pub const ENOSYS: u64 = (-38i64) as u64;

    pub const EINVAL: u64 = (-22i64) as u64;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Call {
    Exit,
    RingEnter,
    RingWait,
    ThreadBase,
    ThreadExit,
    Call,
    Receive,
    ReplyReceive,
    Uptime,
    BlockNotify,
    BlockWait,
    NetworkNotify,
    NetworkWait,
    NvmeReadBatch,
    E1000eNotify,
    E1000eWait,
    E1000eExchange,
    EventWait,
    EventSignal,
    Checkpoint,
    GuestStart,
    GuestRun,
    GuestRead,
    GuestWrite,
    GuestAttach,
    EventRaise,
    Unknown(u64),
}

impl Call {
    pub const fn decode(value: u64) -> Self {
        match value {
            0 => Self::Exit,
            1 => Self::RingEnter,
            2 => Self::ThreadBase,
            3 => Self::RingWait,
            4 => Self::ThreadExit,
            5 => Self::Call,
            6 => Self::Receive,
            7 => Self::ReplyReceive,
            8 => Self::Uptime,
            9 => Self::BlockNotify,
            10 => Self::BlockWait,
            11 => Self::NetworkNotify,
            12 => Self::NetworkWait,
            13 => Self::NvmeReadBatch,
            16 => Self::E1000eNotify,
            17 => Self::E1000eWait,
            18 => Self::E1000eExchange,
            19 => Self::EventWait,
            20 => Self::EventSignal,
            21 => Self::Checkpoint,
            22 => Self::GuestStart,
            23 => Self::GuestRun,
            24 => Self::GuestRead,
            25 => Self::GuestWrite,
            26 => Self::GuestAttach,
            27 => Self::EventRaise,
            other => Self::Unknown(other),
        }
    }

    pub const fn number(self) -> u64 {
        match self {
            Self::Exit => 0,
            Self::RingEnter => 1,
            Self::ThreadBase => 2,
            Self::RingWait => 3,
            Self::ThreadExit => 4,
            Self::Call => 5,
            Self::Receive => 6,
            Self::ReplyReceive => 7,
            Self::Uptime => 8,
            Self::BlockNotify => 9,
            Self::BlockWait => 10,
            Self::NetworkNotify => 11,
            Self::NetworkWait => 12,
            Self::NvmeReadBatch => 13,
            Self::E1000eNotify => 16,
            Self::E1000eWait => 17,
            Self::E1000eExchange => 18,
            Self::EventWait => 19,
            Self::EventSignal => 20,
            Self::Checkpoint => 21,
            Self::GuestStart => 22,
            Self::GuestRun => 23,
            Self::GuestRead => 24,
            Self::GuestWrite => 25,
            Self::GuestAttach => 26,
            Self::EventRaise => 27,
            Self::Unknown(other) => other,
        }
    }
}

#[cfg(test)]
mod tests;

pub mod tmpfs {
    mod protocol;
    pub use protocol::{ProtocolError, Request, Response};
    pub const VERSION: u64 = 1;
    pub const VERSION_SHIFT: u32 = 32;
    pub const PACKET: usize = 64;
    pub const PAYLOAD: usize = 32;
    pub const FILES: usize = 4;
    pub const HANDLES: usize = 8;
    pub const CAPACITY: usize = 8192;
    pub const COMMAND_AT: usize = 0;
    pub const TOKEN_AT: usize = 8;
    pub const OFFSET_AT: usize = 16;
    pub const LENGTH_AT: usize = 24;
    pub const RESPONSE_LENGTH_AT: usize = 16;
    pub const DATA_AT: usize = 32;
    pub const CREATE: u64 = 1;
    pub const LOOKUP: u64 = 2;
    pub const READ: u64 = 3;
    pub const WRITE: u64 = 4;
    pub const TRUNCATE: u64 = 5;
    pub const UNLINK: u64 = 6;
    pub const SHUTDOWN: u64 = 7;
    pub const CLOSE: u64 = 8;
    pub const OK: u64 = 0;
    pub const REFUSED: u64 = 1;
}
