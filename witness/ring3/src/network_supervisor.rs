use core::fmt::{self, Write};

use native_abi::ring::{Completion, Opcode, Submission, status};
use native_abi::witness::SUPERVISOR_AGREED;
use native_abi::witness::echoed::{Count, Report};
use native_abi::{CONSOLE_BYTES, Call, wait};
use net_core::stack::Interface;
use net_core::wire::ethernet::MacAddress;
use net_core::wire::ipv4::Ipv4Address;
use witness_rt::Entry;

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES};
use crate::network_client::PAIRED;
use crate::network_filter::{self, Offered, Program, Source};
use crate::network_link;
use crate::network_setup::{self, COPIES_BYTES, Copies, ENDPOINT, Order, Place};
use crate::network_stack::{self, HANDLES, SESSIONS};
use crate::nic::{self, E1000e, Virtio};
use crate::packet::{read_packet, send_packet};
use crate::world_metrics;
use crate::worlds::{CHILD_FRAMES, create_world, create_world_holding, retire_world};
use crate::{BREACH, E1000E_DRIVER, ECHO, FIRST_ECHO, FLOOD, NEXT_ECHO, STACK, VIRTIO_DRIVER};

// A tenant and the programs that serve on its address, each in a world and a session of its own. Two
// programs of one tenant start with a channel between them.
struct Row {
    tenant: Interface,
    programs: [Option<u64>; SESSIONS],
    // The filter's source and the first and last TCP port it passes. Without one every frame passes.
    filter: Option<(Source, u16, u16)>,
}

const TOPOLOGY: [Row; 3] = [
    row(
        1,
        65,
        [Some(FIRST_ECHO), Some(NEXT_ECHO)],
        Some((Source::Ebpf, 7, 9)),
    ),
    row(2, 66, [Some(ECHO), None], Some((Source::Form, 7, 7))),
    // Its programs attack the service, and no filter stands in their way.
    row(3, 67, [Some(FLOOD), Some(BREACH)], None),
];

// The echo program whose entries into the kernel are counted.
const METERED: Place = Place {
    tenant: 0,
    session: 1,
};

const fn row(
    number: u8,
    host: u8,
    programs: [Option<u64>; SESSIONS],
    filter: Option<(Source, u16, u16)>,
) -> Row {
    Row {
        tenant: Interface {
            hardware: MacAddress([0x02, 0x42, 0x4e, 0x45, 0, number]),
            address: Ipv4Address::new(10, 0, 2, host),
            prefix_length: 24,
            gateway: Some(Ipv4Address::new(10, 0, 2, 2)),
        },
        programs,
        filter,
    }
}

const FILTERS: [Option<Program>; TOPOLOGY.len()] = {
    let mut filters = [None; TOPOLOGY.len()];
    let mut index = 0;
    while index < TOPOLOGY.len() {
        if let Some((source, first, last)) = TOPOLOGY[index].filter {
            let address = TOPOLOGY[index].tenant.address;
            match network_filter::services(source, address, first, last) {
                Some(program) => filters[index] = Some(program),
                None => panic!("the filter of a tenant does not translate or breaks the form"),
            }
        }
        index += 1;
    }
    filters
};

// The driver, the stack and each program.
const PROCESSES: usize = 2 + TOPOLOGY.len() * SESSIONS;
const _: () = assert!(
    PROCESSES <= native_abi::ring::SUBMISSIONS as usize,
    "one ring cannot wait for every process at once"
);

// Runs until every program has ended, or the driver or the stack has, since neither can serve
// without the other. Answers `SUPERVISOR_AGREED` in the first case, and else the exit status of the
// one of these two that ended.
pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut program = BootProgram::open(entry)?;
    // Each filter's code takes one page.
    let code_pages = FILTERS.iter().flatten().count() as u32;
    let started = match nic::start::<Virtio>(&mut program, VIRTIO_DRIVER, code_pages)? {
        None => nic::start::<E1000e>(&mut program, E1000E_DRIVER, code_pages)?,
        started => started,
    };
    let Some((world, quota, process, channel)) = started else {
        show(&mut program, format_args!("network: no card\n"))?;
        return Err(Failure::Refused(Opcode::MemoryCreate, status::UNAVAILABLE));
    };
    let driver = Running { world, process };
    let mut stack = None;
    let mut programs = [const { [const { None }; SESSIONS] }; TOPOLOGY.len()];
    let ended = serve(
        &mut program,
        driver,
        quota,
        channel,
        &mut stack,
        &mut programs,
    );
    let mut retired = Ok(());
    let programs = programs.iter().flatten().flatten();
    // The driver goes before the stack, since it faults on the memory of a stack that is gone.
    for world in programs
        .map(|running| running.world)
        .chain([driver.world])
        .chain(stack)
    {
        retired = retired.and(retire_world(&mut program, world));
    }
    let ended = ended?;
    retired?;
    Ok(ended)
}

fn serve(
    program: &mut BootProgram,
    driver: Running,
    quota: u64,
    channel: u64,
    stack: &mut Option<u64>,
    programs: &mut Programs,
) -> Result<u64, Failure> {
    let (session, data) = (&mut program.session, &mut program.data);
    let filters = Offered::send(session, data, channel, &FILTERS, quota)?;
    let frames = network_stack::frames(TOPOLOGY.len());
    let (world, _) = create_world_holding(program, frames, 1, HANDLES, 0)?;
    *stack = Some(world);
    let (process, control) = join(program, channel, world)?;
    let mut service = Service {
        driver,
        stack: Running { world, process },
        control,
        filters,
        echo_calls: 0,
    };
    supervise(program, &mut service, programs)
}

#[derive(Clone, Copy)]
struct Running {
    world: u64,
    process: u64,
}

struct Service {
    driver: Running,
    stack: Running,
    control: u64,
    filters: Offered,
    // What the metered program had made when it was last looked at.
    echo_calls: u64,
}

// Every program that runs, by tenant and session.
type Programs = [[Option<Running>; SESSIONS]; TOPOLOGY.len()];

fn join(program: &mut BootProgram, driver: u64, world: u64) -> Result<(u64, u64), Failure> {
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
    Ok((process, control))
}

// Starts each program once the stack runs. A program that ends takes only its session and its
// world with it, and the last one of a tenant the tenant.
fn supervise(
    program: &mut BootProgram,
    service: &mut Service,
    programs: &mut Programs,
) -> Result<u64, Failure> {
    let mut event = None;
    let started = start_all(program, service, &mut event, programs);
    while_stack_lives(started)?;
    loop {
        let mut processes = [Some(service.driver.process); PROCESSES];
        processes[1] = Some(service.stack.process);
        for (process, running) in processes[2..].iter_mut().zip(programs.as_flattened()) {
            *process = running.map(|running| running.process);
        }
        let index = wait_for_one(program, processes)?;
        let (ended, line) = match index {
            0 => (service.driver, "network: the driver ended\n"),
            1 => (service.stack, "network: the stack ended\n"),
            _ => {
                let place = Place {
                    tenant: (index - 2) / SESSIONS,
                    session: (index - 2) % SESSIONS,
                };
                if let Some(running) = programs[place.tenant][place.session]
                    && let Some(event) = event
                {
                    if let Some(metered) = programs[METERED.tenant][METERED.session] {
                        service.echo_calls = calls(program, metered)?;
                    }
                    let ended = program.wait(running.process)?;
                    programs[place.tenant][place.session] = None;
                    retire_world(program, running.world)?;
                    let last = programs[place.tenant].iter().all(Option::is_none);
                    let ended = end(program, service, event, place, last, ended);
                    if ended.is_ok() && programs.as_flattened().iter().all(Option::is_none) {
                        return Ok(SUPERVISOR_AGREED);
                    }
                    while_stack_lives(ended)?;
                }
                continue;
            }
        };
        show(program, format_args!("{line}"))?;
        return match program.wait(ended.process)? {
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
    service: &Service,
    event: &mut Option<u64>,
    programs: &mut Programs,
) -> Result<(), Failure> {
    let (session, data) = (&mut program.session, &mut program.data);
    let ([], [opened]) = read_packet(session, data, service.control)?;
    *event = Some(opened);
    for (tenant, (row, running)) in TOPOLOGY.iter().zip(programs).enumerate() {
        if service.filters.is_unfit(tenant) {
            show(
                program,
                format_args!("network: the filter of tenant {tenant} was refused\n"),
            )?;
            continue;
        }
        let mut ends = [None; SESSIONS];
        if row.programs.iter().all(Option::is_some) {
            let pair = program.handle(Opcode::ChannelCreate, 0)?;
            ends = [Some(pair.value), Some(pair.extra)];
        }
        for (session, role) in row.programs.into_iter().enumerate() {
            if let Some(role) = role {
                let place = Place { tenant, session };
                let running = &mut running[session];
                let control = service.control;
                start(
                    program,
                    control,
                    opened,
                    place,
                    role,
                    ends[session],
                    running,
                )?;
            }
        }
    }
    Ok(())
}

// The program's one channel becomes its session with the stack.
fn start(
    program: &mut BootProgram,
    control: u64,
    event: u64,
    place: Place,
    role: u64,
    other: Option<u64>,
    running: &mut Option<Running>,
) -> Result<(), Failure> {
    let world = create_world(program, CHILD_FRAMES, 1)?;
    let spawned = program.spawn_connected(Child {
        world,
        argument: role,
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
    let order = Order::Open(place);
    let (session, data) = (&mut program.session, &mut program.data);
    // Refused only when the program has already ended, which a wait will tell.
    if let Some(other) = other
        && send_packet(session, data, channel, &PAIRED, &[(other, ENDPOINT)]).is_err()
    {
        session.simple(Opcode::Close, other)?;
    }
    let handles = [(channel, ENDPOINT)];
    send_packet(session, data, control, &order.encode(), &handles)?;
    network_link::raise(event)
}

// Ends the session of a program whose world is gone, and tells the host what has been counted until
// now.
fn end(
    program: &mut BootProgram,
    service: &Service,
    event: u64,
    place: Place,
    last: bool,
    (kind, detail): (u64, u64),
) -> Result<(), Failure> {
    let order = Order::End(place);
    let (session, data) = (&mut program.session, &mut program.data);
    send_packet(session, data, service.control, &order.encode(), &[])?;
    network_link::raise(event)?;
    let (bytes, []) = read_packet::<COPIES_BYTES, 0>(session, data, service.control)?;
    if last {
        let order = Order::Retire(place.tenant);
        send_packet(session, data, service.control, &order.encode(), &[])?;
        network_link::raise(event)?;
    }
    let Place { tenant, session } = place;
    show(
        program,
        format_args!(
            "network: program {session} of tenant {tenant} ended with {kind} {detail:#x}\n"
        ),
    )?;
    let copies = Copies::decode(&bytes);
    let refused = |tenant| service.filters.refused(tenant).unwrap_or(0).into();
    for (count, value) in [
        (Count::DriverCalls, calls(program, service.driver)?),
        (Count::StackCalls, calls(program, service.stack)?),
        (Count::EchoCalls, service.echo_calls),
        (Count::FramesIn, copies.frames_in.messages),
        (Count::FrameBytesIn, copies.frames_in.bytes),
        (Count::FramesOut, copies.frames_out.messages),
        (Count::FrameBytesOut, copies.frames_out.bytes),
        (Count::TextsFromPrograms, copies.from_programs.messages),
        (Count::TextBytesFromPrograms, copies.from_programs.bytes),
        (Count::TextsToPrograms, copies.to_programs.messages),
        (Count::TextBytesToPrograms, copies.to_programs.bytes),
        (Count::Strays, copies.strays),
        (Count::RefusedToFirst, refused(0)),
        (Count::RefusedToSecond, refused(1)),
    ] {
        tell(program, Report::Count(count, value))?;
    }
    Ok(())
}

fn calls(program: &mut BootProgram, of: Running) -> Result<u64, Failure> {
    Ok(world_metrics::read(&mut program.session, &program.data, of.world)?.calls)
}

// The host reads a report as the exit status of a program that does nothing else.
fn tell(program: &mut BootProgram, report: Report) -> Result<(), Failure> {
    let child = Child {
        world: 0,
        argument: report.encode(),
        stack_pages: STACK_PAGES,
        grants: None,
    };
    let (process, channel) = program.spawn_with_initializer(child, true, &[])?;
    program.handle(Opcode::Close, channel)?;
    match program.wait(process)? {
        (wait::EXITED, status) if status == report.encode() => Ok(()),
        _ => Err(Failure::Child),
    }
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
