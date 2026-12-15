use native_abi::ring::{DATA_BYTES, Opcode, Submission, status};
use native_abi::{Call, wait, witness};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::supervisor::{
    CHILD_FRAMES_PER_COLOUR, retire_world, usage, with_world, with_world_threads,
};

const PROCESSES: usize = 4;
const COPIES: usize = 16;
const TIMEOUT_NS: u64 = 2_000_000_000;
const ROLE_SHIFT: u32 = witness::DRAWN.trailing_zeros() - PROCESSES.ilog2();
const SAMPLE_BITS: u32 = ROLE_SHIFT - u16::BITS;
const SAMPLE_MASK: u64 = (1 << SAMPLE_BITS) - 1;
const MARKER: usize = DATA_BYTES - size_of::<u64>();
const DRAW_BYTES: usize = 32;

#[derive(Clone, Copy)]
struct CopyWorld {
    world: u64,
    identity: u64,
}

pub(super) fn exercise(program: &mut BootProgram) -> Result<(), Failure> {
    let (reserved, _) = with_world(program, CHILD_FRAMES_PER_COLOUR, usage)?;
    let colours = u32::try_from(reserved / u64::from(CHILD_FRAMES_PER_COLOUR))
        .ok()
        .filter(|&count| count != 0)
        .ok_or(Failure::Child)?;
    let saved = with_world_threads(
        program,
        (PROCESSES as u32 * CHILD_FRAMES_PER_COLOUR).div_ceil(colours),
        PROCESSES as u32 + 1,
        |program, world| {
            let child = Child {
                world,
                argument: witness::behaviour::CHECKPOINT,
                stack_pages: STACK_PAGES,
                grants: None,
            };
            let mut processes = [0; PROCESSES];
            for (role, process) in processes.iter_mut().enumerate() {
                let (handle, channel) = program.spawn_connected(child)?;
                *process = handle;
                handoff::send(
                    &mut program.session,
                    &mut program.data,
                    channel,
                    role as u64,
                    &[],
                )?;
                program.handle(Opcode::Close, channel)?;
            }
            freeze(program, world)?;
            if !matches!(
                program.spawn(child),
                Err(Failure::Refused(Opcode::ProcessSpawn, status::BUSY))
            ) {
                return Err(Failure::Child);
            }
            let snapshot = program.handle(Opcode::WorldSnapshot, world)?;
            let result = (|| {
                if snapshot.extra != PROCESSES as u64 {
                    return Err(Failure::Child);
                }
                let saved = match program.handle(Opcode::WorldSave, snapshot.value) {
                    Err(Failure::Refused(Opcode::WorldSave, status::UNAVAILABLE)) => None,
                    Err(error) => return Err(error),
                    Ok(done) if done.extra != 0 => Some(done.value),
                    Ok(_) => return Err(Failure::Child),
                };
                clone_all(program, world, processes, snapshot.value)?;
                Ok(saved)
            })();
            let closed = program.handle(Opcode::Close, snapshot.value);
            let saved = result?;
            closed?;
            Ok(saved)
        },
    )?;
    if let Some(receipt) = saved {
        let loaded = program.handle(Opcode::WorldLoad, receipt);
        let closed = program.handle(Opcode::Close, receipt);
        let done = loaded?;
        let copy = CopyWorld {
            world: done.value,
            identity: done.extra,
        };
        let check = closed
            .and_then(|_| freeze(program, copy.world))
            .and_then(|_| resume_copy(program, copy));
        let retired = retire_world(program, copy.world);
        let draws = check?;
        if copy.identity == 0
            || draws
                .iter()
                .enumerate()
                .any(|(i, sample)| draws[..i].contains(sample))
        {
            return Err(Failure::Child);
        }
        retired?;
    }
    Ok(())
}

fn freeze(program: &mut BootProgram, world: u64) -> Result<(), Failure> {
    let start = witness_rt::call(Call::Uptime, 0);
    loop {
        match program.handle(Opcode::WorldFreeze, world) {
            Err(Failure::Refused(_, status::BUSY))
                if witness_rt::call(Call::Uptime, 0).saturating_sub(start) < TIMEOUT_NS => {}
            Err(error) => return Err(error),
            Ok(done) if done.value == PROCESSES as u64 => return Ok(()),
            Ok(_) => return Err(Failure::Child),
        }
    }
}

fn clone_all(
    program: &mut BootProgram,
    source: u64,
    processes: [u64; PROCESSES],
    snapshot: u64,
) -> Result<(), Failure> {
    let mut copies = [None; COPIES];
    let mut result = (|| {
        for index in 0..COPIES {
            let done = program.handle(Opcode::WorldClone, snapshot)?;
            copies[index] = Some(CopyWorld {
                world: done.value,
                identity: done.extra,
            });
            if done.extra == 0
                || done.extra & witness::DRAWN != 0
                || copies[..index]
                    .iter()
                    .flatten()
                    .any(|copy| copy.identity == done.extra || copy.world == done.value)
            {
                return Err(Failure::Child);
            }
        }
        for copy in copies.iter().flatten() {
            freeze(program, copy.world)?;
        }
        let mut samples = [[0; PROCESSES]; COPIES + 1];
        samples[0] = resume(program, source, 0, processes)?;
        for (copy, draws) in copies.iter().flatten().zip(&mut samples[1..]) {
            *draws = resume_copy(program, *copy)?;
        }
        let draws = samples.as_flattened();
        if draws
            .iter()
            .enumerate()
            .any(|(i, sample)| draws[..i].contains(sample))
        {
            return Err(Failure::Child);
        }
        Ok(())
    })();
    for copy in copies.into_iter().flatten() {
        result = result.and(retire_world(program, copy.world));
    }
    result
}

fn resume_copy(program: &mut BootProgram, copy: CopyWorld) -> Result<[u64; PROCESSES], Failure> {
    let mut children = [0; PROCESSES];
    for (index, handle) in children.iter_mut().enumerate() {
        *handle = program
            .session
            .submit(Submission::about(
                Opcode::WorldProcess,
                0,
                copy.world,
                index as u64,
            ))?
            .value;
    }
    resume(program, copy.world, copy.identity, children)
}

fn resume(
    program: &mut BootProgram,
    world: u64,
    identity: u64,
    processes: [u64; PROCESSES],
) -> Result<[u64; PROCESSES], Failure> {
    if program.handle(Opcode::WorldResume, world)?.value != PROCESSES as u64 {
        return Err(Failure::Child);
    }
    let mut draws = [0; PROCESSES];
    let mut seen = 0;
    let mut reported = 0;
    for process in processes {
        let (kind, value) = program.wait(process)?;
        let role = ((value & !witness::DRAWN) >> ROLE_SHIFT) as usize;
        if kind != wait::EXITED || value & witness::DRAWN == 0 || seen & (1 << role) != 0 {
            return Err(Failure::Child);
        }
        seen |= 1 << role;
        reported |= ((value >> SAMPLE_BITS) & u64::from(u16::MAX)) << (role * u16::BITS as usize);
        draws[role] = value & SAMPLE_MASK;
    }
    if reported != identity {
        return Err(Failure::Child);
    }
    Ok(draws)
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let mut marker = [0; 8];
    data.read(MARKER, &mut marker);
    if marker != [0; 8] {
        return Err(Failure::Child);
    }
    let (role, []) = handoff::read(&mut session, &mut data, entry.bootstrap_handle())?;
    if role >= PROCESSES as u64 {
        return Err(Failure::Child);
    }
    session.simple(Opcode::Close, entry.bootstrap_handle())?;
    let before = draw(&mut session, &data)?;
    let identity = witness_rt::checkpoint();
    if identity & witness::DRAWN != 0 || read(&data) != before {
        return Err(Failure::Child);
    }
    let fresh = draw(&mut session, &data)?;
    if fresh == before {
        return Err(Failure::Child);
    }
    data.write(MARKER, &identity.to_le_bytes());
    if identity != 0 && witness_rt::checkpoint() != 0 {
        return Err(Failure::Child);
    }
    data.read(MARKER, &mut marker);
    let echo = session.submit(Submission::simple(
        Opcode::Echo,
        0,
        u64::from_le_bytes(marker),
    ))?;
    if echo.value != identity || read(&data) != fresh {
        return Err(Failure::Child);
    }
    let limb = (identity >> (role * u64::from(u16::BITS))) & u64::from(u16::MAX);
    let sample = u64::from_le_bytes(fresh.first_chunk().copied().ok_or(Failure::Child)?);
    Ok(witness::DRAWN | (role << ROLE_SHIFT) | (limb << SAMPLE_BITS) | (sample & SAMPLE_MASK))
}

fn draw(session: &mut Session, data: &Data) -> Result<[u8; DRAW_BYTES], Failure> {
    let request = Submission::simple(Opcode::Random, 0, 0).bytes(0, 0, DRAW_BYTES as u32);
    if session.submit(request)?.value != DRAW_BYTES as u64 {
        return Err(Failure::Child);
    }
    Ok(read(data))
}

fn read(data: &Data) -> [u8; DRAW_BYTES] {
    let mut bytes = [0; DRAW_BYTES];
    data.read(0, &mut bytes);
    bytes
}
