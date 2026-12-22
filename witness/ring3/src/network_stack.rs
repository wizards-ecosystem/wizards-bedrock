use native_abi::ring::status;
use native_abi::{Call, PAGE_BYTES, Rights};
use net_core::stack::{Discard, FRAME_BYTES, Interface, STORAGE_BYTES, Storage};
use packet_ring::{Consumer, Producer};
use socket_abi::TEXT_BYTES;
use witness_rt::{Data, Entry, Ring};

use crate::boot_program::{Failure, Session};
use crate::network_link::{self, FRAME, MESSAGE_BYTES, Shared, StackSide, broken};
use crate::network_poll::poll_packet;
use crate::network_session::{Attachment, SPAN};
use crate::network_setup::{self, Copies, ORDER_BYTES, Order, Place, TENANTS};
use crate::network_share::Share;
use crate::network_sockets::{LISTENERS, Sockets, System, Turn, stale};
use crate::packet::send_packet;

pub(super) const STACK_PAGES: u32 = 64;
pub(super) const HANDLES: u32 = 64;
// Two, so that a successor can open its own while its predecessor still serves.
pub(super) const SESSIONS: usize = 2;
// Each session has its channel and the program's event, and each listener its endpoint. Beside them
// are the two channels of the supervisor and the driver, the driver's event and what one call makes.
const _: () = assert!(
    TENANTS * (SESSIONS * 2 + LISTENERS) + 6 <= HANDLES as usize,
    "the tenants can use up the stack's handles"
);

const MEMORY_BASE: u64 = 0x5000_0000;
const MEMORY_SPAN: u64 = 0x80_0000;
const TENANT_AT: u64 = (STORAGE_BYTES as u64).next_multiple_of(PAGE_BYTES as u64);
const _: () = assert!(
    TENANT_AT + size_of::<Tenant>() as u64 <= MEMORY_SPAN,
    "one tenant's memory runs into the next"
);

// The frames of a world for the stack of this many tenants, with every session open.
pub(super) const fn frames(tenants: usize) -> u32 {
    let tenant = TENANT_AT + size_of::<Tenant>() as u64 + SESSIONS as u64 * SPAN;
    let tenant = tenant.div_ceil(PAGE_BYTES as u64) as u32 + 208;
    2048 + network_link::pages(tenants) + tenants as u32 * tenant
}

// How long a busy stack leaves its channels unread. After a raise it looks at once.
const LOOK_NS: u64 = 10_000_000;

struct Tenant {
    sockets: Sockets,
    sessions: [Option<Attachment>; SESSIONS],
}

impl Tenant {
    const VACANT: Self = Self {
        sockets: Sockets::VACANT,
        sessions: [const { None }; SESSIONS],
    };

    // Ends each session for which `step` fails.
    fn each_session(
        &mut self,
        system: &mut System,
        mut step: impl FnMut(&mut Attachment, &mut Sockets, &mut System) -> Result<(), Failure>,
    ) -> Result<(), Failure> {
        for index in 0..SESSIONS {
            if let Some(attachment) = &mut self.sessions[index]
                && step(attachment, &mut self.sockets, system).is_err()
            {
                self.end(index, system)?;
            }
        }
        Ok(())
    }

    fn end(&mut self, session: usize, system: &mut System) -> Result<(), Failure> {
        match self.sessions.get_mut(session).and_then(Option::take) {
            Some(attachment) => attachment.end(&mut self.sockets.stack, system),
            None => Ok(()),
        }
    }
}

struct Port {
    tenant: &'static mut Tenant,
    storage: &'static mut Storage,
    // `None` once the tenant is dead. The port goes when it has nothing left to send.
    arrivals: Option<Consumer<Shared>>,
    receiving: Share,
    sending: Share,
}

struct Service {
    system: System,
    control: u64,
    driver: u64,
    outgoing: Producer<Shared>,
    ports: [Option<Port>; TENANTS],
    // The tenant whose turn to send is next, or was cut short by a full ring.
    sender: usize,
    copies: Copies,
}

pub(super) fn run(entry: &Entry) -> Result<u64, Failure> {
    let mut session = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::Entry)?;
    let control = entry.bootstrap_handle();
    let (tenants, link) = network_setup::receive(&mut session, &mut data, control)?;
    let StackSide {
        driver,
        outgoing,
        incoming,
    } = StackSide::open(&mut session, &mut data, link, tenants)?;
    let event = network_link::open_event(&mut session)?;
    let event = [(event, Rights::WRITE)];
    send_packet(&mut session, &mut data, control, &[], &event)?;

    // The first session is not used again, since it counts what it has submitted itself.
    let mut ring = Ring::mapped(entry.ring());
    let mut memory = [const { None }; TENANTS];
    for (index, slot) in memory
        .iter_mut()
        .take(tenants.iter().flatten().count())
        .enumerate()
    {
        *slot = Some(memory_of(&mut ring, index)?);
    }
    let mut system = System::new(Session::over(ring), data);
    let mut ports = [const { None }; TENANTS];
    for ((port, memory), arrivals) in ports.iter_mut().zip(memory).zip(incoming) {
        if let (Some((tenant, storage)), Some((interface, arrivals))) = (memory, arrivals) {
            start(tenant, interface, &mut system)?;
            *port = Some(Port {
                tenant,
                storage,
                arrivals: Some(arrivals),
                receiving: Share::default(),
                sending: Share::default(),
            });
        }
    }
    Service {
        system,
        control,
        driver,
        outgoing,
        ports,
        sender: 0,
        copies: Copies::default(),
    }
    .serve()
}

fn memory_of(
    ring: &mut Ring,
    index: usize,
) -> Result<(&'static mut Tenant, &'static mut Storage), Failure> {
    let base = MEMORY_BASE + index as u64 * MEMORY_SPAN;
    let storage = ring.place_zeroed(base).ok_or(Failure::Child)?;
    let tenant = ring
        .place(base + TENANT_AT, Tenant::VACANT)
        .ok_or(Failure::Child)?;
    Ok((tenant, storage))
}

fn start(tenant: &mut Tenant, interface: Interface, system: &mut System) -> Result<(), Failure> {
    let mut key = [0; 16];
    let (first, second) = key.split_at_mut(8);
    first.copy_from_slice(&system.random()?);
    second.copy_from_slice(&system.random()?);
    tenant.sockets.stack.start(interface, key).map_err(stale)
}

impl Service {
    fn serve(mut self) -> Result<u64, Failure> {
        let mut text = [0; TEXT_BYTES];
        let mut seen = 0;
        let mut look_at = 0;
        loop {
            let now = witness_rt::call(Call::Uptime, 0);
            if now >= look_at {
                self.look()?;
                look_at = now.saturating_add(LOOK_NS);
            }
            let mut busy = self.take_arrivals(now)?;
            for port in self.ports.iter_mut().flatten() {
                busy |= port.advance(now, &mut self.system, &mut self.copies, &mut text)?;
            }
            busy |= self.send(now)?;
            if busy {
                continue;
            }
            let (idle, deadline) = self.prepare_sleep()?;
            if idle {
                match crate::event::wait(seen, deadline).cast_signed() {
                    count if count > 0 => {
                        seen = count.cast_unsigned();
                        look_at = 0;
                    }
                    TIMED_OUT => {}
                    _ => return Err(Failure::Child),
                }
            }
            self.end_sleep();
        }
    }

    // Reads what the supervisor asks and the greetings that programs owe.
    fn look(&mut self) -> Result<(), Failure> {
        let Self {
            system,
            control,
            ports,
            copies,
            ..
        } = self;
        while let Some((bytes, [channel])) =
            poll_packet::<ORDER_BYTES, 1>(&mut system.session, &mut system.data, *control)?
        {
            let order = Order::decode(&bytes).ok_or(Failure::Child)?;
            let tenant = match order {
                Order::Open(place) | Order::End(place) => place.tenant,
                Order::Retire(tenant) => tenant,
            };
            let port = ports.get_mut(tenant).and_then(Option::as_mut);
            let port = port.filter(|port| port.arrivals.is_some());
            let port = port.ok_or(Failure::Child)?;
            match order {
                Order::Open(place) => {
                    let slot = port.tenant.sessions.get_mut(place.session);
                    let slot = slot.filter(|slot| slot.is_none()).ok_or(Failure::Child)?;
                    // The program finds its channel closed when the stack cannot have it.
                    match Attachment::open(system, channel, base(place)) {
                        Ok(attachment) => *slot = Some(attachment),
                        Err(_) => system.close(channel)?,
                    }
                }
                Order::End(place) => {
                    port.tenant.end(place.session, system)?;
                    port.tenant.sockets.sweep(system)?;
                    let bytes = copies.encode();
                    send_packet(&mut system.session, &mut system.data, *control, &bytes, &[])?;
                }
                Order::Retire(_) => {
                    port.arrivals = None;
                    for session in 0..SESSIONS {
                        port.tenant.end(session, system)?;
                    }
                    port.tenant.sockets.retire(system)?;
                }
            }
        }
        for port in ports.iter_mut().flatten() {
            port.tenant.each_session(system, |attachment, _, system| {
                attachment.listen_for_greeting(system)
            })?;
        }
        Ok(())
    }

    fn take_arrivals(&mut self, now: u64) -> Result<bool, Failure> {
        let mut frame = [0; MESSAGE_BYTES];
        let mut busy = false;
        let mut asleep = false;
        for port in self.ports.iter_mut().flatten() {
            let Some(arrivals) = &mut port.arrivals else {
                continue;
            };
            let strays =
                |tenant: &Tenant| tenant.sockets.stack.counters().discarded(Discard::Stray);
            let before = strays(port.tenant);
            port.receiving.begin();
            while !port.receiving.is_spent()
                && let Some(message) = arrivals.pop(&mut frame).map_err(broken)?
            {
                if message.kind != FRAME {
                    return Err(Failure::Child);
                }
                busy = true;
                port.receiving.charge(message.length);
                self.copies.frames_in.add(message.length);
                let frame = &frame[..message.length];
                port.tenant.sockets.stack.receive(now, frame, port.storage);
            }
            self.copies.strays += strays(port.tenant) - before;
            port.receiving.rest();
            asleep |= arrivals.release();
        }
        self.raise_driver(asleep).map(|()| busy)
    }

    // One turn for each tenant, or as many as the ring has room for. Answers whether a tenant may
    // have more to send now.
    fn send(&mut self, now: u64) -> Result<bool, Failure> {
        let mut frame = [0; FRAME_BYTES];
        let mut busy = false;
        'pass: for _ in 0..TENANTS {
            let place = &mut self.ports[self.sender];
            if let Some(port) = place {
                port.sending.begin();
                let mut done = false;
                while !done && !port.sending.is_spent() {
                    if !self.outgoing.has_room().map_err(broken)? {
                        break 'pass;
                    }
                    let stack = &mut port.tenant.sockets.stack;
                    let Some(length) = stack.transmit(now, port.storage, &mut frame) else {
                        port.sending.rest();
                        done = true;
                        continue;
                    };
                    port.sending.charge(length);
                    self.copies.frames_out.add(length);
                    self.outgoing
                        .push(FRAME, &frame[..length])
                        .map_err(broken)?;
                }
                busy |= !done;
                if done && port.arrivals.is_none() {
                    *place = None;
                }
            }
            self.sender = (self.sender + 1) % TENANTS;
        }
        let asleep = self.outgoing.publish();
        self.raise_driver(asleep).map(|()| busy)
    }

    fn raise_driver(&self, asleep: bool) -> Result<(), Failure> {
        if !asleep {
            return Ok(());
        }
        match network_link::raise(self.driver) {
            // The driver's end takes nothing here with it.
            Err(Failure::Refused(_, status::DEAD)) => Ok(()),
            raised => raised,
        }
    }

    // Asks every peer for a raise. Answers whether there is still nothing to do, and until when.
    fn prepare_sleep(&mut self) -> Result<(bool, u64), Failure> {
        let mut idle = true;
        let mut deadline = u64::MAX;
        // With no room for a frame, only the driver can end the wait to send.
        let full = !self.outgoing.has_room().map_err(broken)?;
        if full {
            idle = self.outgoing.prepare_sleep().map_err(broken)?;
        }
        for port in self.ports.iter_mut().flatten() {
            if let Some(arrivals) = &mut port.arrivals {
                idle &= arrivals.prepare_sleep().map_err(broken)?;
            }
            port.tenant
                .each_session(&mut self.system, |attachment, sockets, _| {
                    // A session that ends here leaves resets to send.
                    let slept = attachment.prepare_sleep(&sockets.stack);
                    idle &= *slept.as_ref().unwrap_or(&false);
                    slept.map(|_| ())
                })?;
            let sockets = &port.tenant.sockets;
            deadline = deadline.min(sockets.next_deadline());
            if !full {
                deadline = deadline.min(sockets.stack.next_deadline().unwrap_or(u64::MAX));
            }
        }
        Ok((idle, deadline))
    }

    fn end_sleep(&mut self) {
        self.outgoing.end_sleep();
        for port in self.ports.iter_mut().flatten() {
            if let Some(arrivals) = &mut port.arrivals {
                arrivals.end_sleep();
            }
            for attachment in port.tenant.sessions.iter_mut().flatten() {
                attachment.end_sleep();
            }
        }
    }
}

const TIMED_OUT: i64 = -(status::TIMED_OUT as i64);

impl Port {
    // One pass over the tenant's sessions and listeners. Answers whether anything moved.
    fn advance(
        &mut self,
        now: u64,
        system: &mut System,
        copies: &mut Copies,
        text: &mut [u8; TEXT_BYTES],
    ) -> Result<bool, Failure> {
        let storage = &mut *self.storage;
        let mut moved = self.tenant.sockets.expire(now)?;
        self.tenant
            .each_session(system, |attachment, sockets, system| {
                let mut turn = Turn {
                    now,
                    storage,
                    system,
                    copies,
                    text,
                };
                moved |= attachment.serve(sockets, &mut turn)?;
                Ok(())
            })?;
        // Any session of the tenant may hold the listener's endpoint.
        let offered = self.tenant.sockets.offer(now, system)?;
        self.tenant.each_session(system, |attachment, _, _| {
            attachment.wake |= offered;
            attachment.raise()
        })?;
        Ok(moved || offered)
    }
}

const fn base(place: Place) -> u64 {
    network_link::END + (place.tenant * SESSIONS + place.session) as u64 * SPAN
}
