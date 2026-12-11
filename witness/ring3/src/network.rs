use native_abi::ring::{Opcode, Submission, flags, status};
use native_abi::witness::behaviour::NETWORK;
use native_abi::witness::network::{self, BATCH, ROUNDS};
use native_abi::{Call, PAGE_BYTES, Rights, wait};
use virtio::net::{Completed, Direction, PAGES, PAIRS, Queue};
use virtio::split::{self, Memory};
use witness_rt::{Data, Entry};

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES, Session};
use crate::handoff;
use crate::supervisor::{CHILD_FRAMES_PER_COLOUR, with_world};

const MAPPED: u64 = 0x4000_0000;
const IO_TIMEOUT_NS: u64 = 5_000_000_000;

pub(super) fn exercise(program: &mut BootProgram) -> Result<u64, Failure> {
    let memory = program
        .session
        .submit(Submission {
            second: 1,
            flags: flags::NETWORK_QUEUE,
            ..Submission::simple(Opcode::MemoryCreate, 0, PAGES as u64)
        })?
        .value;
    let mut previous = 0;
    for round in 0..ROUNDS {
        previous = with_world(program, CHILD_FRAMES_PER_COLOUR, |program, world| {
            let attached = program.session.submit(Submission {
                second: memory,
                ..Submission::about(Opcode::VirtioNetworkAttach, 0, world, 0)
            })?;
            let generation = attached.value;
            if attached.extra != 1 || generation <= previous {
                return Err(Failure::Child);
            }
            let (process, channel) = program.spawn_connected(Child {
                world,
                argument: NETWORK,
                stack_pages: STACK_PAGES,
                grants: None,
            })?;
            let rights = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
            handoff::offer(program, channel, generation, [(memory, rights)])?;
            handoff::send(
                &mut program.session,
                &mut program.data,
                channel,
                round as u64,
                &[],
            )?;
            program.handle(Opcode::Close, channel)?;
            if program.wait(process)? != (wait::EXITED, network::DRIVER_AGREED) {
                return Err(Failure::Child);
            }
            Ok(generation)
        })?;
    }
    program.handle(Opcode::Close, memory)?;
    Ok(network::SUPERVISOR_AGREED)
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let channel = entry.bootstrap_handle();
    let (generation, [memory]) = handoff::read(&mut session, &mut data, channel)?;
    let (round, []) = handoff::read(&mut session, &mut data, channel)?;
    if round >= ROUNDS as u64 || generation == 0 {
        return Err(Failure::Child);
    }
    session.map(0, memory, MAPPED, PAGES as u32, flags::MAP_WRITE)?;

    let mut addresses = [[0; 2]; PAIRS];
    for (index, pair) in addresses.iter_mut().enumerate() {
        let address = session.submit(Submission {
            offset: index as u64,
            ..Submission::simple(Opcode::VirtioNetworkQueue, 0, generation)
        })?;
        *pair = [address.value, address.extra];
    }
    let mut rx = Queue::new(Direction::Receive, addresses);
    let mut tx = Queue::new(Direction::Transmit, addresses);
    if witness_rt::call_with(Call::NetworkNotify, [generation - 1, 0, 0, 0, 0]).cast_signed()
        != -i64::from(status::DENIED)
    {
        return Err(Failure::Child);
    }
    let mut pages = Pages;
    let frames: [[u8; network::FRAME_BYTES]; BATCH] =
        core::array::from_fn(|member| network::frame(round as usize, member, false));
    let frames = frames
        .each_ref()
        .map(<[u8; network::FRAME_BYTES]>::as_slice);
    rx.receive(&mut pages, BATCH).map_err(|_| Failure::Child)?;
    notify(generation, Direction::Receive)?;
    tx.transmit(&mut pages, &frames)
        .map_err(|_| Failure::Child)?;
    let sequence = notify(generation, Direction::Transmit)?;
    let deadline = witness_rt::call(Call::Uptime, 0).saturating_add(IO_TIMEOUT_NS);
    let sequence = wait_for_interrupt(generation, Direction::Transmit, sequence, deadline)?;
    complete(&mut tx, generation, Direction::Transmit, sequence, deadline)?;
    let received = complete(&mut rx, generation, Direction::Receive, sequence, deadline)?;
    let mut buffer = [0; network::FRAME_BYTES];
    for (member, &packet) in received.packets().iter().enumerate() {
        let frame = rx
            .read_frame(&pages, packet, &mut buffer)
            .map_err(|_| Failure::Child)?;
        if frame != network::frame(round as usize, member, true) {
            return Err(Failure::Child);
        }
    }
    Ok(network::DRIVER_AGREED)
}

fn complete(
    queue: &mut Queue,
    generation: u64,
    direction: Direction,
    mut sequence: u64,
    deadline: u64,
) -> Result<Completed, Failure> {
    loop {
        if let Some(completed) = queue.poll(&Pages).map_err(|_| Failure::Child)? {
            return Ok(completed);
        }
        sequence = wait_for_interrupt(generation, direction, sequence, deadline)?;
    }
}

fn wait_for_interrupt(
    generation: u64,
    direction: Direction,
    sequence: u64,
    deadline: u64,
) -> Result<u64, Failure> {
    call(
        Call::NetworkWait,
        [generation, direction as u64, sequence, deadline, 0],
    )
}

fn notify(generation: u64, direction: Direction) -> Result<u64, Failure> {
    call(Call::NetworkNotify, [generation, direction as u64, 0, 0, 0])
}

fn call(call: Call, arguments: [u64; 5]) -> Result<u64, Failure> {
    let answer = witness_rt::call_with(call, arguments).cast_signed();
    if answer >= 0 {
        Ok(answer as u64)
    } else {
        Err(Failure::Refused(
            Opcode::VirtioNetworkQueue,
            answer.unsigned_abs() as u32,
        ))
    }
}

struct Pages;

impl Pages {
    fn page(index: usize) -> Data {
        Data::mapped(MAPPED + (index * PAGE_BYTES) as u64)
    }
}

impl Memory for Pages {
    fn write(&mut self, page: usize, offset: usize, bytes: &[u8]) -> bool {
        Self::page(page).write(offset, bytes);
        true
    }

    fn write_index(&mut self, page: usize, offset: usize, value: u16) -> bool {
        Self::page(page).write_u16(offset, value);
        true
    }

    fn read_index(&self, page: usize) -> Option<u16> {
        Some(Self::page(page).read_u16(split::RING_INDEX))
    }

    fn read(&self, page: usize, offset: usize, bytes: &mut [u8]) -> bool {
        Self::page(page).read(offset, bytes);
        true
    }
}
