use native_abi::PAGE_BYTES;
use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::snapshot::Header;
use takeover::wire::{Part, Secret};
use witness_rt::SharedMemory;

use crate::boot_program::{BootProgram, Failure};
use crate::durable_link::SERVER_FRAMES;
use crate::takeover_world::{Checkpoint, Digest};

const AT: u64 = SharedMemory::WINDOW.start + (1 << 28);
// Every page the server's world can hold, and beside them its shared code and its records.
const PAGES: u32 = SERVER_FRAMES + 1024;
const BYTES: usize = PAGES as usize * PAGE_BYTES;
pub(super) const PART_BYTES: usize = 8 << 10;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Heading {
    snapshot: [u8; 16],
    base: Option<[u8; 16]>,
    digest: Digest,
    position: u64,
    total: u64,
}

// Memory for the stream of one snapshot on its way out of this machine or into it.
pub(super) struct Stream {
    memory: u64,
    bytes: SharedMemory,
    heading: Option<Heading>,
    done: u64,
}

impl Stream {
    pub(super) fn open(program: &mut BootProgram) -> Result<Self, Failure> {
        let bytes = SharedMemory::mapped(AT, BYTES).ok_or(Failure::Child)?;
        let memory = program.session.memory(PAGES)?;
        program
            .session
            .map(0, memory, AT, PAGES, flags::MAP_WRITE)?;
        Ok(Self {
            memory,
            bytes,
            heading: None,
            done: 0,
        })
    }

    pub(super) const fn clear(&mut self) {
        self.heading = None;
        self.done = 0;
    }

    pub(super) const fn is_vacant(&self) -> bool {
        self.heading.is_none()
    }

    // The stream of `snapshot` as an increment over `base`, or whole if that is zero.
    pub(super) fn export(
        &mut self,
        program: &mut BootProgram,
        checkpoint: &Checkpoint,
        base: u64,
    ) -> Result<(), Failure> {
        let total = program
            .session
            .submit(Submission {
                second: base,
                ..Submission::about(Opcode::WorldExport, 0, checkpoint.snapshot, self.memory)
            })?
            .value;
        let mut header = [0; Header::BYTES];
        self.bytes.read(0, &mut header);
        let header = Header::decode(&header).ok_or(Failure::Child)?;
        self.heading = Some(Heading {
            snapshot: header.identity,
            base: header.base,
            digest: checkpoint.digest,
            position: checkpoint.position,
            total,
        });
        self.done = 0;
        Ok(())
    }

    // The next bytes on their way out, `None` when nothing is.
    pub(super) fn next<'a>(
        &mut self,
        term: u64,
        chunk: &'a mut [u8; PART_BYTES],
    ) -> Option<Part<'a>> {
        let heading = self.heading?;
        let left = usize::try_from(heading.total - self.done).ok()?;
        let bytes = &mut chunk[..left.min(PART_BYTES)];
        self.bytes.read(usize::try_from(self.done).ok()?, bytes);
        let part = Part {
            term,
            snapshot: heading.snapshot,
            base: heading.base,
            digest: heading.digest,
            position: heading.position,
            total: heading.total,
            offset: self.done,
            bytes: Secret(bytes),
        };
        self.done += bytes.len() as u64;
        if self.done == heading.total {
            self.clear();
        }
        Some(part)
    }

    // Answers whether these were the last bytes, and `None` if they do not follow those before.
    pub(super) fn take(&mut self, part: &Part<'_>) -> Option<bool> {
        let heading = Heading {
            snapshot: part.snapshot,
            base: part.base,
            digest: part.digest,
            position: part.position,
            total: part.total,
        };
        if *self.heading.get_or_insert(heading) != heading
            || part.offset != self.done
            || part.total > BYTES as u64
        {
            return None;
        }
        // The decoder holds every part inside its stream.
        self.bytes
            .write(usize::try_from(self.done).ok()?, part.bytes.0);
        self.done += part.bytes.0.len() as u64;
        Some(self.done == heading.total)
    }

    // The snapshot that came in whole, `None` if the stream is damaged or of another base.
    pub(super) fn import(
        &mut self,
        program: &mut BootProgram,
        base: u64,
    ) -> Result<Option<u64>, Failure> {
        let quota = program.grants.quota.ok_or(Failure::Bootstrap)?;
        let made = program.session.submit(Submission {
            second: base,
            offset: self.done,
            ..Submission::about(Opcode::WorldImport, 0, quota, self.memory)
        });
        self.clear();
        match made {
            Ok(made) => Ok(Some(made.value)),
            Err(Failure::Refused(_, status::BAD_BUFFER | status::DENIED)) => Ok(None),
            Err(failure) => Err(failure),
        }
    }
}
