use alloc::vec::Vec;

use extension_code::{MAX_CODE_BYTES, emit};
use extension_form::{Hook, check, rights};

pub use super::paging::{Code, SealedCode};
use super::paging::{CodePlace, Flush};
use crate::mm::pool::{ArenaFrame, Earmark, FrameKind, SEAL_BATCH};
use crate::sync::ThreadContext;

const PAGE_BYTES: usize = x86_paging::PAGE_SIZE as usize;

const _: () = assert!(
    MAX_CODE_BYTES <= SEAL_BATCH * PAGE_BYTES,
    "the longest code must fit one seal and one place"
);

pub const RIGHTS_WORDS: usize = Hook::Rights.descriptor().context_words;

// The rights hook has no frame, yet its code is given a pointer it could read.
static NO_FRAME: [u8; 8] = [0; 8];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refused {
    Program,
    NoMemory,
    NoPlace,
}

// Emitted code in whole pages of the kernel's heap, where nothing executes.
#[derive(Debug)]
pub struct Draft {
    code: Vec<u8>,
}

impl Draft {
    // `blind` is a fresh random word that the program's author never learns.
    pub fn rights(program: &[u8], blind: u32) -> Result<Self, Refused> {
        let checked = check(program, Hook::Rights).map_err(|_| Refused::Program)?;
        let mut code = Vec::new();
        code.try_reserve_exact(SEAL_BATCH * PAGE_BYTES)
            .map_err(|_| Refused::NoMemory)?;
        code.resize(SEAL_BATCH * PAGE_BYTES, 0);
        let emitted = emit(&checked, blind, &mut code).map_err(|_| Refused::Program)?;
        code.truncate(emitted.length().next_multiple_of(PAGE_BYTES));
        Ok(Self { code })
    }

    pub const fn pages(&self) -> u32 {
        (self.code.len() / PAGE_BYTES) as u32
    }

    // Takes `pages` frames; the arena they belong to has a fixed number of places for code.
    pub fn seal(
        self,
        context: &mut ThreadContext,
        frames: &mut Earmark,
    ) -> Result<SealedCode, Refused> {
        let place = CodePlace::take(frames.arena()).ok_or(Refused::NoPlace)?;
        let mut pages = [const { None }; SEAL_BATCH];
        for (page, bytes) in pages.iter_mut().zip(self.code.chunks_exact(PAGE_BYTES)) {
            let mut frame = frames.take(FrameKind::ArenaData).ok_or(Refused::NoMemory)?;
            assert!(
                frame.write_at(0, bytes),
                "a page of code did not fit its frame"
            );
            *page = Some(frame);
        }
        let mut flush = Flush::none();
        let sealing = ArenaFrame::seal_batch(pages, &mut flush);
        flush.wait(context);
        let sealed = sealing.map(|page| {
            page.map(|page| {
                page.finish()
                    .unwrap_or_else(|_| panic!("a code page awaited its flush and is not sealed"))
            })
        });
        Ok(SealedCode::new(place, sealed))
    }
}

impl Code {
    pub fn decide_rights(&self, words: &[u64; RIGHTS_WORDS]) -> bool {
        let entry = core::ptr::with_exposed_provenance::<()>(self.entry() as usize);
        // SAFETY: the pointer is not null, and a function pointer has the size and representation
        // of a data pointer here.
        let run = unsafe {
            core::mem::transmute::<
                *const (),
                unsafe extern "sysv64" fn(*const u64, *const u8, u64) -> u64,
            >(entry)
        };
        // SAFETY: `self` keeps one emitted rights program mapped from `entry`, read-only and
        // executable in every root that Rust runs on, until this returns, and its bytes never
        // change. They were written before the seal, whose flush serialized every processor that
        // could have fetched them. The emitter follows `sysv64` with 112 bytes of stack and no red
        // zone, so an interrupt, a preemption or a move to another processor is harmless at any
        // instruction and none need be off. Rust keeps the direction flag clear at a call. The
        // code of a checked program ends within its cost, reads only its stack and the words of its
        // hook, all of them in `words`, and writes only that stack. It cannot unwind. `NO_FRAME`
        // covers the 8 bytes a mispredicted load may touch.
        let verdict = unsafe { run(words.as_ptr(), NO_FRAME.as_ptr(), 0) };
        verdict == u64::from(rights::ALLOW)
    }
}
