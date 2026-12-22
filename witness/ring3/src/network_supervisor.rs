use native_abi::ring::{Completion, Opcode, Submission, status};
use native_abi::{Call, wait};
use net_core::wire::ethernet::MacAddress;
use net_core::wire::ipv4::Ipv4Address;
use witness_rt::Entry;

use crate::boot_program::{BootProgram, Child, Failure, STACK_PAGES};
use crate::network_setup::{self, Tenant};
use crate::nic::{self, E1000e, Virtio};
use crate::worlds::{CHILD_FRAMES, create_world, retire_world};
use crate::{E1000E_DRIVER, PEER, VIRTIO_DRIVER};

const TOPOLOGY: [Tenant; 2] = [
    Tenant {
        hardware: MacAddress([0x02, 0x42, 0x4e, 0x45, 0, 1]),
        address: Ipv4Address::new(10, 0, 2, 65),
    },
    Tenant {
        hardware: MacAddress([0x02, 0x42, 0x4e, 0x45, 0, 2]),
        address: Ipv4Address::new(10, 0, 2, 66),
    },
];

// Runs until the driver or its peer ends, since neither can serve without the other, and answers the
// exit status of the one that did.
pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut program = BootProgram::open(entry)?;
    let started = match nic::start::<Virtio>(&mut program, VIRTIO_DRIVER)? {
        None => nic::start::<E1000e>(&mut program, E1000E_DRIVER)?,
        started => started,
    };
    let Some((world, driver, channel)) = started else {
        show(&mut program, "network: no card\n")?;
        return Err(Failure::Refused(Opcode::MemoryCreate, status::UNAVAILABLE));
    };
    retiring(&mut program, world, |program| {
        let world = create_world(program, CHILD_FRAMES, 1)?;
        retiring(program, world, |program| {
            join(program, driver, channel, world)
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

fn join(
    program: &mut BootProgram,
    driver: u64,
    driver_channel: u64,
    peer_world: u64,
) -> Result<u64, Failure> {
    let (peer, peer_channel) = program.spawn_connected(Child {
        world: peer_world,
        argument: PEER,
        stack_pages: STACK_PAGES,
        grants: None,
    })?;
    let link = program.handle(Opcode::ChannelCreate, 0)?;
    for (channel, end) in [(driver_channel, link.value), (peer_channel, link.extra)] {
        let (session, data) = (&mut program.session, &mut program.data);
        network_setup::send(session, data, channel, &TOPOLOGY, end)?;
    }
    let (ended, line) = if wait_for_either(program, driver, peer)? {
        (driver, "network: the driver ended\n")
    } else {
        (peer, "network: the driver's peer ended\n")
    };
    show(program, line)?;
    match program.wait(ended)? {
        (wait::EXITED, failure) => Ok(failure),
        _ => Err(Failure::Child),
    }
}

// Answers whether `first` ended. Nothing stays pending on the ring.
fn wait_for_either(program: &mut BootProgram, first: u64, second: u64) -> Result<bool, Failure> {
    let session = &mut program.session;
    let token =
        session.publish(&[first, second].map(|it| Submission::about(Opcode::Wait, 0, it, 0)))?;
    session.enter_and_wait(token);
    let cancel = |token: u32| Submission::simple(Opcode::Cancel, 0, token.into());
    session.publish(&[cancel(token), cancel(token.wrapping_add(1))])?;
    witness_rt::call(Call::RingEnter, 0);
    let mut answers = [Completion {
        token: 0,
        status: 0,
        value: 0,
        extra: 0,
    }; 4];
    session.collect(token, &mut answers)?;
    Ok(answers
        .iter()
        .any(|answer| answer.token == token && answer.status == status::OK))
}

fn show(program: &mut BootProgram, line: &str) -> Result<(), Failure> {
    let Some(console) = program.grants.console else {
        return Ok(());
    };
    program.data.write(0, line.as_bytes());
    let request = Submission::about(Opcode::WriteConsole, 0, console, 0);
    program
        .session
        .submit(request.bytes(0, 0, line.len() as u32))
        .map(|_| ())
}
