use core::fmt;

use native_abi::guest::{Exit, Resume};

use crate::mm::pool::{ArenaId, Earmark};
use crate::sync::ThreadContext;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    Unsupported(&'static str),
    NoMemory,
    OutsideRam,
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(what) => write!(formatter, "this processor has no {what}"),
            Self::NoMemory => formatter.write_str("the arena has no frame for the guest"),
            Self::OutsideRam => formatter.write_str("the address is outside guest RAM"),
        }
    }
}

impl core::error::Error for Refusal {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunRefusal {
    NotStarted,
    Busy,
    Stopped,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Start {
    pub rip: u64,
    pub rsi: u64,
    pub cr3: u64,
    pub gdt_base: u64,
}

// What the guest's time stamp counter reads.
#[derive(Clone, Copy)]
pub enum Counter<'source> {
    // The processor's counter plus this, modulo 2^64.
    Offset(u64),
    Served(&'source dyn Fn() -> u64),
}

#[derive(Clone, Copy, Debug)]
pub struct Clock<'source> {
    pub hz: u64,
    pub counter: Counter<'source>,
    // A reading of this processor's own counter; `u64::MAX` is none.
    pub deadline: u64,
}

impl fmt::Debug for Counter<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Offset(offset) => formatter.debug_tuple("Offset").field(offset).finish(),
            Self::Served(_) => formatter.write_str("Served"),
        }
    }
}

pub fn supported() -> Result<(), Refusal> {
    todo!()
}

#[derive(Debug)]
pub struct Guest(());

impl Guest {
    pub const FRAMES: u32 = 8;

    pub fn new(_earmark: &mut Earmark, _bytes: u64) -> Result<Self, Refusal> {
        todo!()
    }

    pub fn restore(_earmark: &mut Earmark, _image: &GuestImage) -> Result<Self, Refusal> {
        todo!()
    }

    pub fn bytes(&self) -> u64 {
        todo!()
    }

    #[must_use = "a guest starts once"]
    pub fn start(&mut self, _start: Start) -> bool {
        todo!()
    }

    pub fn read(&self, _at: u64, _into: &mut [u8]) -> Result<(), Refusal> {
        todo!()
    }

    pub fn write(
        &mut self,
        _context: &mut ThreadContext,
        _at: u64,
        _from: &[u8],
    ) -> Result<(), Refusal> {
        todo!()
    }

    // `proceed` runs with interrupts enabled after each host interrupt; `false` ends the run.
    pub fn run(
        &mut self,
        _context: &mut ThreadContext,
        _resume: Resume,
        _clock: Clock<'_>,
        _proceed: &mut dyn FnMut() -> bool,
    ) -> Result<Exit, RunRefusal> {
        todo!()
    }

    pub fn freeze(
        &self,
        _context: &mut ThreadContext,
        _arena: ArenaId,
    ) -> Result<GuestImage, Refusal> {
        todo!()
    }
}

// A frozen guest: its touched pages and processor state, freed with the last clone of this value.
#[derive(Clone, Debug)]
pub struct GuestImage(());

impl GuestImage {
    pub fn bytes(&self) -> u64 {
        todo!()
    }
}
