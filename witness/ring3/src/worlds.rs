use core::num::NonZeroU32;
use core::sync::atomic::{AtomicU32, Ordering};

use native_abi::ring::Opcode;
use native_abi::world;

use crate::boot_program::{BootProgram, Failure};

pub(super) const CHILD_FRAMES: u32 = 8192;
const CHILD_HANDLES: u32 = 8;
const PROBE_FRAMES_PER_COLOUR: u32 = 8;
static COLOURS: AtomicU32 = AtomicU32::new(0);

pub(super) fn create_world(
    program: &mut BootProgram,
    frames: u32,
    threads: u32,
) -> Result<u64, Failure> {
    create_world_holding(program, frames, threads, CHILD_HANDLES)
}

pub(super) fn create_world_holding(
    program: &mut BootProgram,
    frames: u32,
    threads: u32,
    handles: u32,
) -> Result<u64, Failure> {
    if COLOURS.load(Ordering::Relaxed) == 0 {
        let probe = request_world(program, PROBE_FRAMES_PER_COLOUR, 1, CHILD_HANDLES)?;
        let reserved = usage(program, probe).map(|(reserved, _)| reserved);
        retire_world(program, probe)?;
        let colours = u32::try_from(reserved? / u64::from(PROBE_FRAMES_PER_COLOUR))
            .map_err(|_| Failure::Child)?;
        COLOURS.store(colours, Ordering::Relaxed);
    }
    let colours = NonZeroU32::new(COLOURS.load(Ordering::Relaxed)).ok_or(Failure::Child)?;
    request_world(program, frames.div_ceil(colours.get()), threads, handles)
}

fn request_world(
    program: &mut BootProgram,
    frames_per_colour: u32,
    threads: u32,
    handles: u32,
) -> Result<u64, Failure> {
    let mut request = [0; world::BYTES];
    for (at, value) in [
        (world::offset::VERSION, world::VERSION),
        (world::offset::FRAMES_PER_COLOUR, frames_per_colour),
        (world::offset::THREADS, threads),
        (world::offset::HANDLES, handles),
    ] {
        request[at..][..4].copy_from_slice(&value.to_le_bytes());
    }
    Ok(program.request(Opcode::WorldCreate, &request)?.value)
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
