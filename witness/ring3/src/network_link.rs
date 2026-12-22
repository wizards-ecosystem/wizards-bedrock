use native_abi::ring::{Opcode, Submission, flags};
use native_abi::{Call, PAGE_BYTES, Rights};
use net_core::stack::Interface;
use packet_ring::{Consumer, Error, Layout, Memory, Producer};
use socket_abi::Part;
use witness_rt::{Data, SharedMemory};

use crate::boot_program::{Failure, Session};
use crate::gate::call;
use crate::network_setup::TENANTS;
use crate::packet::{read_packet, send_packet};

// The object the stack's world owns and shares with the driver: the ring from the stack to the
// card, then one ring of arrivals for each tenant, each from a page of its own.
const DEPARTURES: Layout = Layout::new(128, 1536);
// Room for four connections with 32 KiB on its way in and as much being acknowledged, 184 frames.
const ARRIVALS: Layout = Layout::new(256, 1536);
const DEPARTURE_PAGES: usize = DEPARTURES.bytes().div_ceil(PAGE_BYTES);
const ARRIVAL_PAGES: usize = ARRIVALS.bytes().div_ceil(PAGE_BYTES);
const BASE: u64 = SharedMemory::WINDOW.start;
// The first address of the window past the widest link.
pub(super) const END: u64 = BASE + pages(TENANTS) as u64 * PAGE_BYTES as u64;

pub(super) const MESSAGE_BYTES: usize = DEPARTURES.message_bytes();
const _: () = assert!(
    ARRIVALS.message_bytes() == MESSAGE_BYTES,
    "the two kinds of ring hold different frames"
);
// The kind of every message on the link.
pub(super) const FRAME: u16 = 1;

// The bytes of both greetings: the version, then the tenant count both sides must agree on.
const VERSION: u32 = 1;
const GREETING_BYTES: usize = 8;

pub(super) struct Shared(SharedMemory);

impl Memory for Shared {
    fn load(&self, at: usize) -> u32 {
        self.0.load(at)
    }

    fn store(&mut self, at: usize, value: u32) {
        self.0.store(at, value);
    }

    fn read(&self, at: usize, into: &mut [u8]) {
        self.0.read(at, into);
    }

    fn write(&mut self, at: usize, bytes: &[u8]) {
        self.0.write(at, bytes);
    }
}

fn departures() -> Result<Shared, Failure> {
    SharedMemory::mapped(BASE, DEPARTURES.bytes())
        .map(Shared)
        .ok_or(Failure::Child)
}

fn arrivals(tenant: usize) -> Result<Shared, Failure> {
    SharedMemory::mapped(
        BASE + u64::from(pages(tenant)) * PAGE_BYTES as u64,
        ARRIVALS.bytes(),
    )
    .map(Shared)
    .ok_or(Failure::Child)
}

pub(super) const fn pages(tenants: usize) -> u32 {
    (DEPARTURE_PAGES + tenants * ARRIVAL_PAGES) as u32
}

fn greeting(tenants: usize) -> [u8; GREETING_BYTES] {
    let mut bytes = [0; GREETING_BYTES];
    bytes[..4].copy_from_slice(&VERSION.to_le_bytes());
    bytes[4..].copy_from_slice(&(tenants as u32).to_le_bytes());
    bytes
}

fn check_greeting(bytes: [u8; GREETING_BYTES], tenants: usize) -> Result<(), Failure> {
    (bytes == greeting(tenants))
        .then_some(())
        .ok_or(Failure::Child)
}

// The two ends of one ring of a session object.
pub(super) fn producer(object: &SharedMemory, part: Part) -> Producer<Shared> {
    let bytes = object.part(part.at, part.layout.bytes());
    Producer::new(Shared(bytes), part.layout)
}

pub(super) fn consumer(object: &SharedMemory, part: Part) -> Consumer<Shared> {
    let bytes = object.part(part.at, part.layout.bytes());
    Consumer::new(Shared(bytes), part.layout)
}

pub(super) fn open_event(session: &mut Session) -> Result<u64, Failure> {
    Ok(session.simple(Opcode::EventOpen, 0)?.value)
}

pub(super) fn raise(event: u64) -> Result<(), Failure> {
    call(Call::EventRaise, Opcode::EventOpen, [event, 0, 0, 0, 0]).map(|_| ())
}

pub(super) fn broken(_: Error) -> Failure {
    Failure::Child
}

pub(super) struct StackSide {
    pub(super) driver: u64,
    pub(super) outgoing: Producer<Shared>,
    pub(super) incoming: [Option<(Interface, Consumer<Shared>)>; TENANTS],
}

impl StackSide {
    // Makes the shared object, offers it with this process's event, and takes the driver's event.
    pub(super) fn open(
        session: &mut Session,
        data: &mut Data,
        link: u64,
        tenants: [Option<Interface>; TENANTS],
    ) -> Result<Self, Failure> {
        let count = tenants.iter().flatten().count();
        let memory = session
            .submit(Submission {
                second: 1,
                flags: flags::SHAREABLE,
                ..Submission::simple(Opcode::MemoryCreate, 0, pages(count).into())
            })?
            .value;
        session.map(0, memory, BASE, pages(count), flags::MAP_WRITE)?;
        let event = open_event(session)?;
        let shared = Rights::READ.union(Rights::WRITE).union(Rights::MAP);
        send_packet(
            session,
            data,
            link,
            &greeting(count),
            &[(memory, shared), (event, Rights::WRITE)],
        )?;
        let (answer, [driver]) = read_packet(session, data, link)?;
        check_greeting(answer, count)?;
        session.simple(Opcode::Close, link)?;
        let mut incoming = [const { None }; TENANTS];
        for (index, (port, tenant)) in incoming.iter_mut().zip(tenants).enumerate() {
            if let Some(tenant) = tenant {
                *port = Some((tenant, Consumer::new(arrivals(index)?, ARRIVALS)));
            }
        }
        Ok(Self {
            driver,
            outgoing: Producer::new(departures()?, DEPARTURES),
            incoming,
        })
    }
}

pub(super) struct DriverSide {
    pub(super) stack: u64,
    pub(super) outgoing: Consumer<Shared>,
    pub(super) incoming: [Option<(Interface, Producer<Shared>)>; TENANTS],
}

impl DriverSide {
    // Maps the object the stack offers, answers with this process's event and raises the stack's.
    pub(super) fn open(
        session: &mut Session,
        data: &mut Data,
        link: u64,
        tenants: [Option<Interface>; TENANTS],
    ) -> Result<Self, Failure> {
        let count = tenants.iter().flatten().count();
        let (offer, [memory, stack]) = read_packet(session, data, link)?;
        check_greeting(offer, count)?;
        session.map(0, memory, BASE, pages(count), flags::MAP_WRITE)?;
        session.simple(Opcode::Close, memory)?;
        let event = open_event(session)?;
        send_packet(
            session,
            data,
            link,
            &greeting(count),
            &[(event, Rights::WRITE)],
        )?;
        raise(stack)?;
        session.simple(Opcode::Close, link)?;
        let mut incoming = [const { None }; TENANTS];
        for (index, (port, tenant)) in incoming.iter_mut().zip(tenants).enumerate() {
            if let Some(tenant) = tenant {
                *port = Some((tenant, Producer::new(arrivals(index)?, ARRIVALS)));
            }
        }
        Ok(Self {
            stack,
            outgoing: Consumer::new(departures()?, DEPARTURES),
            incoming,
        })
    }
}
