mod receive;
#[cfg(test)]
mod tests;
mod transmit;

use core::fmt;
use core::net::SocketAddrV4;

use crate::connection::{self, Policy, State};
use crate::datagram::Datagram;
use crate::interface::Peer;
use crate::isn::IsnGenerator;
use crate::neighbor::{Neighbors, Resolution};
use crate::queue::Queue;
use crate::round_trip::SECOND_NS;
use crate::storage::{self, CAPACITY, ECHOES};
use crate::table::Table;
use crate::wire::icmp::QUOTE_BYTES;
use crate::wire::ipv4::Ipv4Address;
use crate::wire::tcp;

pub use crate::connection::Connection;
pub use crate::datagram::Socket;
pub use crate::interface::Interface;
pub use crate::listener::{BACKLOG, Listener};
pub use crate::storage::{
    CONNECTIONS, DATAGRAM_BYTES, DATAGRAM_SOCKETS, FRAME_BYTES, Frame, RECEIVE_BYTES, SEND_BYTES,
    STORAGE_BYTES, Storage,
};
pub use crate::table::Handle;

pub const LISTENERS: usize = 4;

const ANSWERS: usize = 64;
const EPHEMERAL_FIRST: u16 = 49_152;
const EPHEMERAL_COUNT: u64 = 16_384;
// A peer that never finishes keeps a connection its program has closed for no longer than this.
const ABANDONED_LIFE_NS: u64 = 180 * SECOND_NS;

const FIRST_SOCKET: usize = CONNECTIONS;
const FIRST_LISTENER: usize = FIRST_SOCKET + DATAGRAM_SOCKETS;
const SOURCES: usize = FIRST_LISTENER + LISTENERS;
const NEVER: u64 = u64::MAX;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Error {
    Interface,
    NotStarted,
    Stale,
    Port,
    Full,
    Unreachable,
    TooLong,
    Connection(connection::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Interface => formatter.write_str("interface addresses that no host can have"),
            Self::NotStarted => formatter.write_str("stack not started"),
            Self::Stale => formatter.write_str("handle to a socket that is gone"),
            Self::Port => formatter.write_str("port zero or in use"),
            Self::Full => formatter.write_str("no room in the stack"),
            Self::Unreachable => formatter.write_str("no route to one host at that address"),
            Self::TooLong => formatter.write_str("datagram longer than a packet"),
            Self::Connection(error) => error.fmt(formatter),
        }
    }
}

impl core::error::Error for Error {}

impl From<connection::Error> for Error {
    fn from(error: connection::Error) -> Self {
        Self::Connection(error)
    }
}

// Why a frame, or the answer to one, went no further.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Discard {
    NotStarted,
    Malformed,
    // Sent to another hardware address, so the link gave it to the wrong stack.
    Stray,
    // Broadcast or sent to this hardware address, but for another host.
    NotOurs,
    Unsupported,
    Fragment,
    Source,
    Unsolicited,
    NoSocket,
    BacklogFull,
    ConnectionsFull,
    QueueFull,
    RateLimited,
    // The neighbour did not answer, so a frame of ours was lost.
    Unreachable,
}

const DISCARDS: usize = Discard::Unreachable as usize + 1;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Counters {
    pub frames_received: u64,
    pub frames_sent: u64,
    // Payload copied between frames, buffers and callers. An arriving segment counts whole.
    pub bytes_copied: u64,
    discarded: [u64; DISCARDS],
}

impl Counters {
    const ZERO: Self = Self {
        frames_received: 0,
        frames_sent: 0,
        bytes_copied: 0,
        discarded: [0; DISCARDS],
    };

    pub const fn discarded(&self, cause: Discard) -> u64 {
        self.discarded[cause as usize]
    }

    fn discard(&mut self, cause: Discard) {
        self.discarded[cause as usize] += 1;
    }

    fn copied(&mut self, bytes: usize) {
        self.bytes_copied += bytes as u64;
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Reply {
    Arp,
    Segment(tcp::Header),
    PortUnreachable([u8; QUOTE_BYTES]),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Echo {
    peer: Peer,
    identifier: u16,
    sequence: u16,
    length: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Limit {
    // Each limit draws its own budgets, or a peer could read one by using up the other.
    purpose: u8,
    second: u64,
    spent: u64,
}

impl Limit {
    const REFUSALS: Self = Self::new(0);
    const ECHO_REPLIES: Self = Self::new(1);

    const fn new(purpose: u8) -> Self {
        Self {
            purpose,
            second: 0,
            spent: 0,
        }
    }

    // The budget varies each second by a keyed amount, so that a peer counting its own answers
    // learns little about how many others drew.
    fn admit(&mut self, now: u64, keys: &IsnGenerator, least: u64) -> bool {
        let second = now / SECOND_NS;
        if second != self.second {
            *self = Self {
                second,
                spent: 0,
                ..*self
            };
        }
        let mut message = [self.purpose; 9];
        message[..8].copy_from_slice(&second.to_le_bytes());
        let admitted = self.spent < least + keys.hash(&message) % least;
        if admitted {
            self.spent += 1;
        }
        admitted
    }
}

#[derive(Debug)]
pub struct Stack {
    interface: Option<Interface>,
    keys: IsnGenerator,
    // The latest time any call has brought.
    clock: u64,
    draws: u64,
    connections: Table<Connection, CONNECTIONS>,
    // Set once the program has closed the connection, so that nobody can read it any more.
    abandoned_at: [Option<u64>; CONNECTIONS],
    sockets: Table<Socket, DATAGRAM_SOCKETS>,
    listeners: Table<Listener, LISTENERS>,
    neighbors: Neighbors,
    answers: Queue<(Peer, Reply), ANSWERS>,
    echoes: Queue<Echo, ECHOES>,
    refusals: Limit,
    echo_replies: Limit,
    // Never later than the time the source has something to send. Too early costs one look.
    due: [u64; SOURCES],
    cursor: usize,
    counters: Counters,
}

impl Stack {
    // For a static, because the tables are too large to pass through a call stack.
    pub const VACANT: Self = Self {
        interface: None,
        keys: IsnGenerator::new([0; 16]),
        clock: 0,
        draws: 0,
        connections: Table::EMPTY,
        abandoned_at: [None; CONNECTIONS],
        sockets: Table::EMPTY,
        listeners: Table::EMPTY,
        neighbors: Neighbors::EMPTY,
        answers: Queue::EMPTY,
        echoes: Queue::EMPTY,
        refusals: Limit::REFUSALS,
        echo_replies: Limit::ECHO_REPLIES,
        due: [NEVER; SOURCES],
        cursor: 0,
        counters: Counters::ZERO,
    };

    // Drops everything an earlier use left. The key must be random and used for nothing else.
    pub fn start(&mut self, interface: Interface, key: [u8; 16]) -> Result<(), Error> {
        if !interface.is_usable() {
            return Err(Error::Interface);
        }
        self.connections.clear();
        self.sockets.clear();
        self.listeners.clear();
        self.interface = Some(interface);
        self.keys = IsnGenerator::new(key);
        self.abandoned_at = [None; CONNECTIONS];
        self.neighbors = Neighbors::EMPTY;
        self.answers = Queue::EMPTY;
        self.echoes = Queue::EMPTY;
        self.refusals = Limit::REFUSALS;
        self.echo_replies = Limit::ECHO_REPLIES;
        self.due = [NEVER; SOURCES];
        self.counters = Counters::ZERO;
        Ok(())
    }

    pub const fn counters(&self) -> &Counters {
        &self.counters
    }

    pub fn listen(&mut self, port: u16) -> Result<Handle<Listener>, Error> {
        if port == 0 || self.is_listening(port) {
            return Err(Error::Port);
        }
        self.listeners
            .insert(Listener::new(port))
            .ok_or(Error::Full)
    }

    pub fn accept(
        &mut self,
        listener: Handle<Listener>,
    ) -> Result<Option<Handle<Connection>>, Error> {
        let index = self.listeners.index_of(listener).ok_or(Error::Stale)?;
        let listener = self.listeners.at_mut(index).ok_or(Error::Stale)?;
        Ok(listener.accepted.pop().map(|(_, connection)| connection))
    }

    // Resets the connections nobody accepted.
    pub fn stop_listening(&mut self, listener: Handle<Listener>) -> Result<(), Error> {
        while let Some(connection) = self.accept(listener)? {
            self.abort(connection)?;
        }
        self.listeners.remove(listener.index());
        self.due[FIRST_LISTENER + listener.index()] = NEVER;
        Ok(())
    }

    pub fn connect(&mut self, now: u64, remote: SocketAddrV4) -> Result<Handle<Connection>, Error> {
        let interface = self.interface.ok_or(Error::NotStarted)?;
        if !interface.can_reach(remote) {
            return Err(Error::Unreachable);
        }
        self.observe(now);
        if !self.make_room() {
            return Err(Error::Full);
        }
        let port = self.ephemeral_port(remote, |stack, port| {
            stack.is_listening(port) || stack.find_connection(port, remote).is_some()
        })?;
        let local = SocketAddrV4::new(interface.address, port);
        let initial = self.keys.generate(self.clock, local, remote);
        let connection = Connection::open(self.clock, local, remote, initial, CAPACITY);
        self.insert(connection).ok_or(Error::Full)
    }

    // A connection that the peer or the network has ended stays until the program closes it.
    pub fn connection(&self, connection: Handle<Connection>) -> Result<&Connection, Error> {
        let index = self.connections.index_of(connection).ok_or(Error::Stale)?;
        self.connections.at(index).ok_or(Error::Stale)
    }

    pub fn set_policy(
        &mut self,
        connection: Handle<Connection>,
        policy: Policy,
    ) -> Result<(), Error> {
        self.touch(connection)?.policy = policy;
        Ok(())
    }

    pub fn write(
        &mut self,
        now: u64,
        connection: Handle<Connection>,
        data: &[u8],
        storage: &mut Storage,
    ) -> Result<usize, Error> {
        self.observe(now);
        let send = storage::connection(storage, connection.index())
            .ok_or(Error::Stale)?
            .send;
        let clock = self.clock;
        let count = self.touch(connection)?.write(clock, send, data)?;
        self.counters.copied(count);
        Ok(count)
    }

    pub fn read(
        &mut self,
        connection: Handle<Connection>,
        out: &mut [u8],
        storage: &mut Storage,
    ) -> Result<usize, Error> {
        let receive = storage::connection(storage, connection.index())
            .ok_or(Error::Stale)?
            .receive;
        let count = self
            .touch(connection)?
            .read(receive, out)
            .map_err(connection::Error::from)?;
        self.counters.copied(count);
        Ok(count)
    }

    // Ends sending. The program goes on reading.
    pub fn shutdown(&mut self, now: u64, connection: Handle<Connection>) -> Result<(), Error> {
        self.observe(now);
        let clock = self.clock;
        self.touch(connection)?.close(clock);
        Ok(())
    }

    // Ends the handle. What was written still goes out, but bytes that nobody read, or that come
    // later, reset the connection, because the peer must not take them for delivered.
    pub fn close(&mut self, now: u64, connection: Handle<Connection>) -> Result<(), Error> {
        self.observe(now);
        let clock = self.clock;
        let open = self.touch(connection)?;
        if open.status().readable > 0 {
            return self.abort(connection);
        }
        open.close(clock);
        let index = connection.index();
        self.abandoned_at[index] = Some(self.clock);
        self.connections.disown(index);
        self.reap(index);
        Ok(())
    }

    pub fn abort(&mut self, connection: Handle<Connection>) -> Result<(), Error> {
        let index = self.connections.index_of(connection).ok_or(Error::Stale)?;
        self.reset(index);
        Ok(())
    }

    // Those whose program has closed them too, so nothing is left for a peer to answer.
    pub fn reset_connections(&mut self) {
        for index in 0..CONNECTIONS {
            self.reset(index);
        }
    }

    // Without a port, one is chosen.
    pub fn bind(&mut self, port: Option<u16>) -> Result<Handle<Socket>, Error> {
        let port = match port {
            Some(port) if port == 0 || self.is_bound(port) => return Err(Error::Port),
            Some(port) => port,
            None => {
                let anyone = SocketAddrV4::new(Ipv4Address::UNSPECIFIED, 0);
                self.ephemeral_port(anyone, Self::is_bound)?
            }
        };
        self.sockets.insert(Socket::new(port)).ok_or(Error::Full)
    }

    // Ends the handle. Datagrams already accepted for sending still go, and hold the port until then.
    pub fn unbind(&mut self, socket: Handle<Socket>) -> Result<(), Error> {
        let index = self.sockets.index_of(socket).ok_or(Error::Stale)?;
        if let Some(socket) = self.sockets.at_mut(index) {
            socket.unbound = true;
        }
        self.sockets.disown(index);
        self.due[FIRST_SOCKET + index] = 0;
        Ok(())
    }

    pub fn bound_port(&self, socket: Handle<Socket>) -> Result<u16, Error> {
        let index = self.sockets.index_of(socket).ok_or(Error::Stale)?;
        let socket = self.sockets.at(index).ok_or(Error::Stale)?;
        Ok(socket.port)
    }

    pub fn send_datagram(
        &mut self,
        socket: Handle<Socket>,
        remote: SocketAddrV4,
        data: &[u8],
        storage: &mut Storage,
    ) -> Result<(), Error> {
        let interface = self.interface.ok_or(Error::NotStarted)?;
        let index = self.sockets.index_of(socket).ok_or(Error::Stale)?;
        let socket = self.sockets.at_mut(index).ok_or(Error::Stale)?;
        if !interface.can_reach(remote) {
            return Err(Error::Unreachable);
        }
        let length = data.len();
        if length > DATAGRAM_BYTES {
            return Err(Error::TooLong);
        }
        let (slot, lost) = socket
            .sending
            .push(Datagram { remote, length })
            .ok_or(Error::Full)?;
        if lost {
            self.counters.discard(Discard::Unreachable);
        }
        storage::sending(storage, index, slot)[..length].copy_from_slice(data);
        self.due[FIRST_SOCKET + index] = 0;
        self.counters.copied(length);
        Ok(())
    }

    // The bytes stay in place until the storage is passed to another call.
    pub fn receive_datagram<'a>(
        &mut self,
        socket: Handle<Socket>,
        storage: &'a mut Storage,
    ) -> Result<Option<(SocketAddrV4, &'a [u8])>, Error> {
        let index = self.sockets.index_of(socket).ok_or(Error::Stale)?;
        let socket = self.sockets.at_mut(index).ok_or(Error::Stale)?;
        let Some((slot, datagram)) = socket.received.pop() else {
            return Ok(None);
        };
        let bytes = &storage::received(storage, index, slot)[..datagram.length];
        Ok(Some((datagram.remote, bytes)))
    }

    fn observe(&mut self, now: u64) {
        self.clock = self.clock.max(now);
    }

    // For a call that may give the connection something to send.
    fn touch(&mut self, connection: Handle<Connection>) -> Result<&mut Connection, Error> {
        let index = self.connections.index_of(connection).ok_or(Error::Stale)?;
        self.due[index] = 0;
        self.connections.at_mut(index).ok_or(Error::Stale)
    }

    fn is_listening(&self, port: u16) -> bool {
        self.listeners
            .position(|listener| listener.port == port)
            .is_some()
    }

    fn is_bound(&self, port: u16) -> bool {
        self.sockets
            .position(|socket| socket.port == port)
            .is_some()
    }

    fn find_connection(&self, port: u16, remote: SocketAddrV4) -> Option<usize> {
        self.connections.position(|connection| {
            connection.remote() == remote
                && connection.local().port() == port
                && connection.status().state != State::Closed
        })
    }

    fn insert(&mut self, connection: Connection) -> Option<Handle<Connection>> {
        let handle = self.connections.insert(connection)?;
        self.due[handle.index()] = 0;
        Some(handle)
    }

    fn has_place(&self) -> bool {
        self.connections.has_room() || self.spent().is_some()
    }

    fn make_room(&mut self) -> bool {
        if self.connections.has_room() {
            return true;
        }
        let Some(index) = self.spent() else {
            return false;
        };
        self.release(index);
        true
    }

    // With no free slot, the one closed longest ago whose peer has everything we sent goes.
    fn spent(&self) -> Option<usize> {
        (0..CONNECTIONS)
            .filter(|&index| {
                self.connections.at(index).is_some_and(|connection| {
                    let state = connection.status().state;
                    matches!(state, State::FinWait2 | State::TimeWait)
                })
            })
            .filter_map(|index| self.abandoned_at[index].map(|at| (at, index)))
            .min()
            .map(|(_, index)| index)
    }

    fn release(&mut self, index: usize) {
        self.connections.remove(index);
        self.abandoned_at[index] = None;
        self.due[index] = NEVER;
    }

    fn reap(&mut self, index: usize) {
        let ended = self
            .connections
            .at(index)
            .is_some_and(|connection| connection.status().state == State::Closed);
        if ended && self.abandoned_at[index].is_some() {
            self.release(index);
        }
    }

    // The reset is lost when no address of the neighbour is known, not even one that has expired. The
    // peer's next segment brings another.
    fn reset(&mut self, index: usize) {
        let Some(connection) = self.connections.at_mut(index) else {
            return;
        };
        let address = *connection.remote().ip();
        let reset = connection.abort();
        self.release(index);
        let next_hop = self
            .interface
            .and_then(|interface| interface.next_hop(address));
        if let (Some(reset), Some(next_hop)) = (reset, next_hop)
            && let Resolution::Known(hardware) = self.neighbors.resolve(self.clock, next_hop)
        {
            self.reply(Peer { hardware, address }, Reply::Segment(reset));
        }
    }

    fn reply(&mut self, peer: Peer, reply: Reply) {
        if self.answers.push((peer, reply)).is_none() {
            self.counters.discard(Discard::QueueFull);
        }
    }

    // No two draws under one key hash the same message.
    fn draw(&mut self, purpose: SocketAddrV4) -> u64 {
        self.draws = self.draws.wrapping_add(1);
        let mut message = [0; 14];
        message[..4].copy_from_slice(&purpose.ip().octets());
        message[4..6].copy_from_slice(&purpose.port().to_be_bytes());
        message[6..].copy_from_slice(&self.draws.to_le_bytes());
        self.keys.hash(&message)
    }

    fn ephemeral_port(
        &mut self,
        remote: SocketAddrV4,
        is_taken: impl Fn(&Self, u16) -> bool,
    ) -> Result<u16, Error> {
        let start = self.draw(remote) % EPHEMERAL_COUNT;
        (0..EPHEMERAL_COUNT)
            .map(|step| EPHEMERAL_FIRST + ((start + step) % EPHEMERAL_COUNT) as u16)
            .find(|&port| !is_taken(self, port))
            .ok_or(Error::Full)
    }
}
