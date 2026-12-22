use core::num::NonZeroU32;
use core::sync::atomic::{AtomicU32, Ordering};

use native_abi::ring::{Opcode, Submission};
use native_abi::world;

use crate::boot_program::{BootProgram, Failure};

pub(super) const CHILD_FRAMES: u32 = 8192;
pub(super) const CHILD_HANDLES: u32 = 8;
const PROBE_FRAMES_PER_COLOUR: u32 = 8;
static COLOURS: AtomicU32 = AtomicU32::new(0);

pub(super) fn create_world(
    program: &mut BootProgram,
    frames: u32,
    threads: u32,
) -> Result<u64, Failure> {
    create_world_holding(program, frames, threads, CHILD_HANDLES, 0).map(|(world, _)| world)
}

// The world and, unless `code_pages` is zero, the quota for as many pages of code of its own.
pub(super) fn create_world_holding(
    program: &mut BootProgram,
    frames: u32,
    threads: u32,
    handles: u32,
    code_pages: u32,
) -> Result<(u64, u64), Failure> {
    if COLOURS.load(Ordering::Relaxed) == 0 {
        let (probe, _) = request_world(program, PROBE_FRAMES_PER_COLOUR, 1, CHILD_HANDLES, 0)?;
        let reserved = usage(program, probe).map(|(reserved, _)| reserved);
        retire_world(program, probe)?;
        let colours = u32::try_from(reserved? / u64::from(PROBE_FRAMES_PER_COLOUR))
            .map_err(|_| Failure::Child)?;
        COLOURS.store(colours, Ordering::Relaxed);
    }
    let colours = NonZeroU32::new(COLOURS.load(Ordering::Relaxed)).ok_or(Failure::Child)?;
    let frames_per_colour = frames.div_ceil(colours.get());
    request_world(program, frames_per_colour, threads, handles, code_pages)
}

fn request_world(
    program: &mut BootProgram,
    frames_per_colour: u32,
    threads: u32,
    handles: u32,
    code_pages: u32,
) -> Result<(u64, u64), Failure> {
    let parent = match (code_pages, program.grants.quota) {
        (0, _) => 0,
        (_, Some(quota)) => quota,
        (_, None) => return Err(Failure::Bootstrap),
    };
    let mut request = [0; world::BYTES];
    for (at, value) in [
        (world::offset::VERSION, world::VERSION),
        (world::offset::FRAMES_PER_COLOUR, frames_per_colour),
        (world::offset::THREADS, threads),
        (world::offset::HANDLES, handles),
        (world::offset::CODE_PAGES, code_pages),
    ] {
        request[at..][..4].copy_from_slice(&value.to_le_bytes());
    }
    program.data.write(0, &request);
    let made = program.session.submit(Submission {
        second: parent,
        ..Submission::simple(Opcode::WorldCreate, 0, 0)
    })?;
    Ok((made.value, made.extra))
}

pub(super) fn retire_world(program: &mut BootProgram, child: u64) -> Result<(), Failure> {
    let killed = program.handle(Opcode::WorldKill, child);
    let closed = program.handle(Opcode::Close, child);
    killed?;
    closed?;
    Ok(())
}

pub(super) fn usage(program: &mut BootProgram, world: u64) -> Result<(u64, u64), Failure> {
    let inspected = program.handle(Opcode::WorldInspect, world)?;
    Ok((inspected.value, inspected.extra))
}
