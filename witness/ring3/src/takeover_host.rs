use core::net::SocketAddrV4;

use net_core::connection::{Policy, State};
use net_core::stack::{
    self, Connection, Frame, Handle, Interface, Listener, Socket, Stack, Storage,
};
use net_core::wire::arp::{self, Operation, Packet};
use net_core::wire::ethernet::{self, EtherType, Header, MacAddress};
use net_core::wire::ipv4::Ipv4Address;
use takeover::{Ask, Grant, Identity};

use crate::boot_program::{BootProgram, Failure};
use crate::durable_link::{self, stale};

pub(super) const SERVICE: Interface = interface([0, 2]);
const ARBITER: SocketAddrV4 = SocketAddrV4::new(Ipv4Address::new(10, 77, 0, 1), 7101);
const LINK_PORT: u16 = 7100;
// Ethernet's shortest frame without the checksum the card adds.
const SHORTEST_FRAME: usize = 60;

const fn interface([third, fourth]: [u8; 2]) -> Interface {
    Interface {
        hardware: MacAddress([0x02, 0x42, 0x54, 0x4b, third, fourth]),
        address: Ipv4Address::new(10, 77, third, fourth),
        prefix_length: 16,
        gateway: None,
    }
}

// The two bytes of an identity that are a machine's address and stay when it draws a new identity.
pub(super) const ADDRESS_BYTES: usize = 2;

pub(super) const fn address(Identity([third, fourth, ..]): Identity) -> Interface {
    interface([third, fourth])
}

// Tells every machine on the network that this one answers for the service's address.
pub(super) fn announcement(into: &mut Frame) -> Option<usize> {
    let header = Header {
        destination: MacAddress::BROADCAST,
        source: SERVICE.hardware,
        ether_type: EtherType::Arp,
    };
    let start = ethernet::emit(header, into).ok()?;
    let packet = Packet {
        operation: Operation::Request,
        sender_hardware: SERVICE.hardware,
        sender_protocol: SERVICE.address,
        target_hardware: MacAddress([0; 6]),
        target_protocol: SERVICE.address,
    };
    let length = arp::emit(packet, into.get_mut(start..)?).ok()?;
    into.get_mut(start + length..SHORTEST_FRAME)?.fill(0);
    Some(SHORTEST_FRAME)
}

// This machine under its own address: what it asks the arbiter and its end of a link.
pub(super) struct Host {
    stack: &'static mut Stack,
    storage: &'static mut Storage,
    arbiter: Handle<Socket>,
    joiners: Handle<Listener>,
}

impl Host {
    pub(super) fn start(
        program: &mut BootProgram,
        stack: &'static mut Stack,
        storage: &'static mut Storage,
        me: Identity,
    ) -> Result<Self, Failure> {
        durable_link::start(&mut program.session, &program.data, stack, address(me))?;
        Ok(Self {
            arbiter: stack.bind(None).map_err(stale)?,
            joiners: stack.listen(LINK_PORT).map_err(stale)?,
            stack,
            storage,
        })
    }

    pub(super) fn receive(&mut self, now: u64, frame: &[u8]) {
        self.stack.receive(now, frame, self.storage);
    }

    pub(super) fn transmit(&mut self, now: u64, frame: &mut Frame) -> Option<usize> {
        self.stack.transmit(now, self.storage, frame)
    }

    pub(super) fn next_deadline(&self) -> u64 {
        self.stack.next_deadline().unwrap_or(u64::MAX)
    }

    // A request that is lost, here or on the way, is made again.
    pub(super) fn ask(&mut self, ask: Ask) -> Result<(), Failure> {
        let bytes = ask.encode();
        match self
            .stack
            .send_datagram(self.arbiter, ARBITER, &bytes, self.storage)
        {
            Ok(()) | Err(stack::Error::Full) => Ok(()),
            Err(error) => Err(stale(error)),
        }
    }

    pub(super) fn granted(&mut self) -> Result<Option<Grant>, Failure> {
        while let Some((from, bytes)) = self
            .stack
            .receive_datagram(self.arbiter, self.storage)
            .map_err(stale)?
        {
            if from == ARBITER
                && let Ok(grant) = Grant::decode(bytes)
            {
                return Ok(Some(grant));
            }
        }
        Ok(None)
    }

    pub(super) fn joiner(&mut self) -> Result<Option<Handle<Connection>>, Failure> {
        let joiner = self.stack.accept(self.joiners).map_err(stale)?;
        if let Some(connection) = joiner {
            self.hurry(connection)?;
        }
        Ok(joiner)
    }

    pub(super) fn connect(
        &mut self,
        now: u64,
        holder: Identity,
    ) -> Result<Handle<Connection>, Failure> {
        let remote = SocketAddrV4::new(address(holder).address, LINK_PORT);
        let connection = self.stack.connect(now, remote).map_err(stale)?;
        self.hurry(connection)?;
        Ok(connection)
    }

    // A frame can wait for each message.
    fn hurry(&mut self, connection: Handle<Connection>) -> Result<(), Failure> {
        let policy = Policy {
            nagle: false,
            ..Policy::default()
        };
        self.stack.set_policy(connection, policy).map_err(stale)
    }

    // How many bytes a connection takes now, or `None` once it carries nothing more both ways.
    pub(super) fn room(&self, connection: Handle<Connection>) -> Option<usize> {
        let status = self.stack.connection(connection).ok()?.status();
        let is_open = !status.peer_finished && status.state != State::Closed;
        is_open.then_some(status.writable)
    }

    pub(super) fn write(
        &mut self,
        now: u64,
        connection: Handle<Connection>,
        bytes: &[u8],
    ) -> Option<usize> {
        self.stack.write(now, connection, bytes, self.storage).ok()
    }

    pub(super) fn read(
        &mut self,
        connection: Handle<Connection>,
        into: &mut [u8],
    ) -> Option<usize> {
        self.stack.read(connection, into, self.storage).ok()
    }

    pub(super) fn abort(&mut self, connection: Handle<Connection>) {
        // A connection that has already gone needs no end.
        let _ = self.stack.abort(connection);
    }
}
