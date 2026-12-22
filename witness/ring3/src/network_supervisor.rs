use core::fmt::{self, Write};

use native_abi::ring::{Completion, Opcode, Submission, status};
use native_abi::{CONSOLE_BYTES, Call, wait};
use net_core::stack::Interface;
use net_core::wire::ethernet::MacAddress;
use net_core::wire::ipv4::Ipv4Address;
use witness_rt::Entry;

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES};
use crate::network_filter::{self, Offered, Program};
use crate::network_link;
use crate::network_setup::{self, COPIES_BYTES, Copies, ENDPOINT, Order, Place, Tally};
use crate::network_stack::{self, HANDLES};
use crate::nic::{self, E1000e, Virtio};
use crate::packet::{read_packet, send_packet};
use crate::worlds::{CHILD_FRAMES, create_world, create_world_holding, retire_world};
use crate::{E1000E_DRIVER, ECHO, STACK, VIRTIO_DRIVER};

// A tenant and the program that serves on its address, in a world of its own.
struct Row {
    tenant: Interface,
    program: u64,
    // The first and last TCP port that frames may reach. Without them every frame may.
    ports: Option<(u16, u16)>,
}

const TOPOLOGY: [Row; 2] = [row(1, 65, ECHO, None), row(2, 66, ECHO, Some((7, 7)))];

const fn row(number: u8, host: u8, program: u64, ports: Option<(u16, u16)>) -> Row {
    Row {
        tenant: Interface {
            hardware: MacAddress([0x02, 0x42, 0x4e, 0x45, 0, number]),
            address: Ipv4Address::new(10, 0, 2, host),
            prefix_length: 24,
            gateway: Some(Ipv4Address::new(10, 0, 2, 2)),
        },
        program,
        ports,
    }
}

const FILTERS: [Option<Program>; TOPOLOGY.len()] = {
    let mut filters = [None; TOPOLOGY.len()];
    let mut index = 0;
    while index < TOPOLOGY.len() {
        if let Some((first, last)) = TOPOLOGY[index].ports {
            let address = TOPOLOGY[index].tenant.address;
            match network_filter::services(address, first, last) {
                Ok(program) => filters[index] = Some(program),
                Err(_) => panic!("the filter of a tenant breaks the form"),
            }
        }
        index += 1;
    }
    filters
};

// The driver, the stack and each program.
const PROCESSES: usize = 2 + TOPOLOGY.len();
const _: () = assert!(
    PROCESSES <= native_abi::ring::SUBMISSIONS as usize,
    "one ring cannot wait for every process at once"
);

// Runs until the driver or the stack ends, since neither can serve without the other, and answers
// the exit status of the one that did.
pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut program = BootProgram::open(entry)?;
    // Each filter's code takes one page.
    let code_pages = FILTERS.iter().flatten().count() as u32;
    let started = match nic::start::<Virtio>(&mut program, VIRTIO_DRIVER, code_pages)? {
        None => nic::start::<E1000e>(&mut program, E1000E_DRIVER, code_pages)?,
        started => started,
    };
    let Some((world, quota, driver, channel)) = started else {
        show(&mut program, format_args!("network: no card\n"))?;
        return Err(Failure::Refused(Opcode::MemoryCreate, status::UNAVAILABLE));
    };
    retiring(&mut program, world, |program| {
        let (session, data) = (&mut program.session, &mut program.data);
        let filters = Offered::send(session, data, channel, &FILTERS, quota)?;
        let frames = network_stack::frames(TOPOLOGY.len());
        let (world, _) = create_world_holding(program, frames, 1, HANDLES, 0)?;
        retiring(program, world, |program| {
            let stack = join(program, channel, world)?;
            let mut programs = [const { None }; TOPOLOGY.len()];
            let ended = supervise(program, driver, &stack, &filters, &mut programs);
            let mut retired = Ok(());
            for running in programs.into_iter().flatten() {
                retired = retired.and(retire_world(program, running.world));
            }
            let ended = ended?;
            retired?;
            Ok(ended)
        })
    })
}

// Ends `world` whatever `with` answers, since a world outlives the last handle to it.
fn retiring<T>(
    program: &mut BootProgram,
    world: u64,
    with: impl FnOnce(&mut BootProgram) -> Result<T, Failure>,
) -> Result<T, Failure> {
    let answer = with(program);
    let retired = retire_world(program, world);
    let answer = answer?;
    retired?;
    Ok(answer)
}

struct Stack {
    process: u64,
    control: u64,
}

struct Running {
    world: u64,
    process: u64,
}

fn join(program: &mut BootProgram, driver: u64, world: u64) -> Result<Stack, Failure> {
    let (process, control) = program.spawn_connected(Child {
        world,
        argument: STACK,
        stack_pages: network_stack::STACK_PAGES,
        grants: None,
    })?;
    let link = program.handle(Opcode::ChannelCreate, 0)?;
    let tenants = TOPOLOGY.map(|row| row.tenant);
    for (channel, end) in [(driver, link.value), (control, link.extra)] {
        let (session, data) = (&mut program.session, &mut program.data);
        network_setup::send(session, data, channel, &tenants, end)?;
    }
    Ok(Stack { process, control })
}

// Starts each program once the stack runs, and ends with the driver or the stack. A program that
// ends takes only its session and its world with it.
fn supervise(
    program: &mut BootProgram,
    driver: u64,
    stack: &Stack,
    filters: &Offered,
    programs: &mut [Option<Running>; TOPOLOGY.len()],
) -> Result<u64, Failure> {
    let mut event = None;
    let started = start_all(program, stack, filters, &mut event, programs);
    while_stack_lives(started)?;
    loop {
        let mut processes = [Some(driver); PROCESSES];
        processes[1] = Some(stack.process);
        for (process, running) in processes[2..].iter_mut().zip(&*programs) {
            *process = running.as_ref().map(|running| running.process);
        }
        let index = wait_for_one(program, processes)?;
        let (ended, line) = match index {
            0 => (driver, "network: the driver ended\n"),
            1 => (stack.process, "network: the stack ended\n"),
            _ => {
                let tenant = index - 2;
                if let Some(running) = programs[tenant].take() {
                    let ended = program.wait(running.process);
                    let retired = retire_world(program, running.world);
                    let ended = ended?;
                    retired?;
                    if let Some(event) = event {
                        while_stack_lives(end(program, stack, filters, event, tenant, ended))?;
                    }
                }
                continue;
            }
        };
        show(program, format_args!("{line}"))?;
        return match program.wait(ended)? {
            (wait::EXITED, failure) => Ok(failure),
            _ => Err(Failure::Child),
        };
    }
}

// The end of the stack is no failure here, because the wait that follows names it.
fn while_stack_lives(result: Result<(), Failure>) -> Result<(), Failure> {
    match result {
        Err(Failure::Refused(_, status::PEER_CLOSED | status::DEAD)) => Ok(()),
        result => result,
    }
}

fn start_all(
    program: &mut BootProgram,
    stack: &Stack,
    filters: &Offered,
    event: &mut Option<u64>,
    programs: &mut [Option<Running>; TOPOLOGY.len()],
) -> Result<(), Failure> {
    let (session, data) = (&mut program.session, &mut program.data);
    let ([], [opened]) = read_packet(session, data, stack.control)?;
    *event = Some(opened);
    for (tenant, (row, running)) in TOPOLOGY.iter().zip(programs).enumerate() {
        if filters.is_unfit(tenant) {
            show(
                program,
                format_args!("network: the filter of tenant {tenant} was refused\n"),
            )?;
            continue;
        }
        start(program, stack, opened, tenant, row, running)?;
    }
    Ok(())
}

// The program's one channel becomes its session with the stack.
fn start(
    program: &mut BootProgram,
    stack: &Stack,
    event: u64,
    tenant: usize,
    row: &Row,
    running: &mut Option<Running>,
) -> Result<(), Failure> {
    let world = create_world(program, CHILD_FRAMES, 1)?;
    let spawned = program.spawn_connected(Child {
        world,
        argument: row.program,
        stack_pages: STACK_PAGES,
        grants: None,
    });
    let (process, channel) = match spawned {
        Ok(spawned) => spawned,
        Err(failure) => {
            let _ = retire_world(program, world);
            return Err(failure);
        }
    };
    *running = Some(Running { world, process });
    let order = Order::Open(Place { tenant, session: 0 });
    let (session, data) = (&mut program.session, &mut program.data);
    let handles = [(channel, ENDPOINT)];
    send_packet(session, data, stack.control, &order.encode(), &handles)?;
    network_link::raise(event)
}

// Ends the session of a program whose world is gone, and shows what the stack has copied and the
// filters have refused until now.
fn end(
    program: &mut BootProgram,
    stack: &Stack,
    filters: &Offered,
    event: u64,
    tenant: usize,
    (kind, detail): (u64, u64),
) -> Result<(), Failure> {
    let order = Order::End(Place { tenant, session: 0 });
    let (session, data) = (&mut program.session, &mut program.data);
    send_packet(session, data, stack.control, &order.encode(), &[])?;
    network_link::raise(event)?;
    let (bytes, []) = read_packet::<COPIES_BYTES, 0>(session, data, stack.control)?;
    show(
        program,
        format_args!("network: program {tenant} ended with {kind} {detail:#x}\n"),
    )?;
    let copies = Copies::decode(&bytes);
    for (name, Tally { messages, bytes }) in [
        ("frames in", copies.frames_in),
        ("frames out", copies.frames_out),
        ("from programs", copies.from_programs),
        ("to programs", copies.to_programs),
    ] {
        show(
            program,
            format_args!("network: {name}: {messages} copies of {bytes} bytes\n"),
        )?;
    }
    for tenant in 0..TOPOLOGY.len() {
        if let Some(refused) = filters.refused(tenant) {
            show(
                program,
                format_args!("network: the filter of tenant {tenant} refused {refused} frames\n"),
            )?;
        }
    }
    Ok(())
}

// Answers the index of a process that has ended. Nothing stays pending on the ring.
fn wait_for_one(
    program: &mut BootProgram,
    processes: [Option<u64>; PROCESSES],
) -> Result<usize, Failure> {
    let session = &mut program.session;
    let mut waits = [Submission::simple(Opcode::Wait, 0, 0); PROCESSES];
    let mut indices = [0; PROCESSES];
    let mut count = 0;
    for (index, process) in processes.into_iter().enumerate() {
        if let Some(process) = process {
            waits[count].handle = process;
            indices[count] = index;
            count += 1;
        }
    }
    let first = session.publish(&waits[..count])?;
    session.enter_and_wait(first);
    let cancels = core::array::from_fn::<_, PROCESSES, _>(|index| {
        let token = first.wrapping_add(index as u32);
        Submission::simple(Opcode::Cancel, 0, token.into())
    });
    session.publish(&cancels[..count])?;
    witness_rt::call(Call::RingEnter, 0);
    let mut answers = [Completion {
        token: 0,
        status: 0,
        value: 0,
        extra: 0,
    }; 2 * PROCESSES];
    let answers = &mut answers[..2 * count];
    session.collect(first, answers)?;
    answers
        .iter()
        .filter(|answer| answer.status == status::OK)
        .find_map(|answer| {
            let index = answer.token.wrapping_sub(first) as usize;
            indices[..count].get(index).copied()
        })
        .ok_or(Failure::Child)
}

struct Line {
    bytes: [u8; CONSOLE_BYTES],
    length: usize,
}

impl Write for Line {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let end = self.length + text.len();
        self.bytes
            .get_mut(self.length..end)
            .ok_or(fmt::Error)?
            .copy_from_slice(text.as_bytes());
        self.length = end;
        Ok(())
    }
}

fn show(program: &mut BootProgram, text: fmt::Arguments<'_>) -> Result<(), Failure> {
    let Some(console) = program.grants.console else {
        return Ok(());
    };
    let mut line = Line {
        bytes: [0; CONSOLE_BYTES],
        length: 0,
    };
    line.write_fmt(text).map_err(|_| Failure::Child)?;
    let bytes = &line.bytes[..line.length];
    program.data.write(0, bytes);
    let request = Submission::about(Opcode::WriteConsole, 0, console, 0);
    program
        .session
        .submit(request.bytes(0, 0, bytes.len() as u32))
        .map(|_| ())
}
