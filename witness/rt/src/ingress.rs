use core::ops::Range;
use core::ptr;

use extension_code::emit;
use extension_form::{Hook, check, ingress};
use native_abi::PAGE_BYTES;
use native_abi::ring::{Opcode, Submission, flags};

use crate::{Ring, SharedMemory};

const PAGE: u64 = PAGE_BYTES as u64;
const CONTEXT_WORDS: usize = Hook::Ingress.descriptor().context_words;

// No Rust object lies here, and `Ring::submit` keeps every other caller's mappings out.
pub(crate) const CODE: Range<u64> = SharedMemory::WINDOW.end..SharedMemory::WINDOW.end + 256 * PAGE;
// The code is written here, so no address of `CODE` is ever writable.
const DRAFT: u64 = SharedMemory::WINDOW.end - PAGE;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    // The checker refused it, or its code is longer than a page.
    Program,
    Kernel,
}

// A tenant's packet filter as one page of sealed code, which stays mapped for the program's life.
#[derive(Debug)]
pub struct IngressFilter {
    entry: usize,
}

impl IngressFilter {
    // Takes one page of `quota` and the free `slot`. `blind` is a fresh random word that the
    // filter's author never learns. Nothing may be pending or unread on `ring`.
    pub fn load(
        ring: &mut Ring,
        quota: u64,
        slot: u32,
        program: &[u8],
        blind: u32,
    ) -> Result<Self, Refused> {
        let mut code = [0; PAGE_BYTES];
        let checked = check(program, Hook::Ingress).map_err(|_| Refused::Program)?;
        emit(&checked, blind, &mut code).map_err(|_| Refused::Program)?;
        let entry = CODE.start + u64::from(slot) * PAGE;
        if entry >= CODE.end {
            return Err(Refused::Kernel);
        }
        let mut object = ring
            .complete(Submission::simple(Opcode::MemoryCreate, 0, 1))
            .ok_or(Refused::Kernel)?;
        let mapped = seal_at(ring, quota, &mut object, entry, &code);
        let closed = ring.complete(Submission::about(Opcode::Close, 0, object, 0));
        mapped.and(closed).ok_or(Refused::Kernel)?;
        let entry = entry as usize;
        // Another holder of this ring could have taken its answers, so the page speaks for itself.
        holds(entry, &code)
            .then_some(Self { entry })
            .ok_or(Refused::Kernel)
    }

    // Whether the frame may reach the tenant.
    pub fn passes(&self, frame: &[u8]) -> bool {
        let words: [u64; CONTEXT_WORDS] = [frame.len() as u64];
        let mut short = [0; 8];
        let start = match short.get_mut(..frame.len()) {
            Some(bytes) => {
                bytes.copy_from_slice(frame);
                short.as_ptr()
            }
            None => frame.as_ptr(),
        };
        let entry = ptr::with_exposed_provenance::<()>(self.entry);
        // SAFETY: the pointer is not null, and a function pointer has the size and representation
        // of a data pointer here.
        let run = unsafe {
            core::mem::transmute::<
                *const (),
                unsafe extern "sysv64" fn(*const u64, *const u8, u64) -> u64,
            >(entry)
        };
        // SAFETY: `load` read this crate's emitted ingress code back from `entry`, where only a
        // sealed page is ever mapped and nothing unmaps it, so its bytes never change. They were
        // written before the seal, whose flush serialized every processor that
        // could have fetched them. The emitter follows
        // `sysv64` with 112 bytes of stack and no red zone. The code of a checked program ends
        // within 4096 instructions, reads only its stack, `words` and the frame below its length,
        // writes only its stack and cannot unwind. A mispredicted load touches the frame or the 8
        // bytes from `start`, which `short` covers when the frame does not.
        let verdict = unsafe { run(words.as_ptr(), start, frame.len() as u64) };
        verdict == u64::from(ingress::PASS)
    }
}

fn seal_at(
    ring: &mut Ring,
    quota: u64,
    object: &mut u64,
    entry: u64,
    code: &[u8; PAGE_BYTES],
) -> Option<u64> {
    let mut draft = SharedMemory::mapped(DRAFT, PAGE_BYTES)?;
    let page = Submission {
        length: 1,
        ..Submission::simple(Opcode::Map, 0, 0)
    };
    ring.complete(Submission {
        second: *object,
        argument: DRAFT,
        flags: flags::MAP_WRITE,
        ..page
    })?;
    draft.write(0, code);
    ring.complete(Submission {
        opcode: Opcode::Unmap,
        argument: DRAFT,
        ..page
    })?;
    *object = ring.complete(Submission {
        handle: *object,
        second: quota,
        flags: flags::SEAL_EXECUTE,
        ..Submission::simple(Opcode::MemorySeal, 0, 0)
    })?;
    ring.complete(Submission::simple(Opcode::Reserve, 0, 1).offset(entry))?;
    ring.complete(Submission {
        second: *object,
        argument: entry,
        flags: flags::MAP_EXECUTE,
        ..page
    })
}

fn holds(entry: usize, code: &[u8; PAGE_BYTES]) -> bool {
    code.as_chunks::<8>()
        .0
        .iter()
        .enumerate()
        .all(|(index, word)| {
            let at = ptr::with_exposed_provenance::<u64>(entry + index * 8);
            // SAFETY: the aligned word lies in `CODE`, where no Rust object lies and a read finds
            // sealed bytes or faults.
            unsafe { at.read_volatile() }.to_ne_bytes() == *word
        })
}

// Whether the kernel would act on an address of `CODE` in the caller's own space.
pub(crate) fn reaches_code(submission: Submission) -> bool {
    // As the kernel will read it, since `Opcode::Unknown` can hold the number of a known one.
    let submission = Submission::decode(&submission.encode());
    let (start, pages) = match submission.opcode {
        Opcode::Map | Opcode::Unmap if submission.handle == 0 => {
            (submission.argument, u64::from(submission.length))
        }
        Opcode::Reserve if submission.handle == 0 && submission.offset != 0 => {
            (submission.offset, submission.argument)
        }
        Opcode::ThreadCreate => (submission.argument, 1),
        _ => return false,
    };
    let end = start.saturating_add(pages.max(1).saturating_mul(PAGE));
    start < CODE.end && end > CODE.start
}
