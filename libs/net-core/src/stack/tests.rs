use core::net::SocketAddrV4;

use super::{FRAME_BYTES, Handle, Interface, STORAGE_BYTES, Stack, Storage};
use crate::connection::{Connection, State};
use crate::interface::Peer;
use crate::listener::{BACKLOG, HALF_OPEN};
use crate::round_trip::SECOND_NS;
use crate::wire::ethernet::MacAddress;
use crate::wire::ipv4::{Ipv4Address, Protocol};
use crate::wire::tcp::{self, Flags};

const PORT: u16 = 7;

struct Host {
    stack: Box<Stack>,
    storage: Box<Storage>,
}

fn interface(last: u8) -> Interface {
    Interface {
        hardware: MacAddress([2, 0, 0, 0, 0, last]),
        address: Ipv4Address::new(10, 0, 0, last),
        prefix_length: 16,
        gateway: None,
    }
}

impl Host {
    fn start(last: u8) -> Self {
        let mut stack = Box::new(Stack::VACANT);
        stack.start(interface(last), [last; 16]).unwrap();
        let storage = vec![0; STORAGE_BYTES].into_boxed_slice();
        Self {
            stack,
            storage: storage.try_into().unwrap(),
        }
    }

    fn send_all(&mut self, now: u64, mut deliver: impl FnMut(&[u8])) -> usize {
        let mut out = [0; FRAME_BYTES];
        let mut sent = 0;
        while let Some(length) = self.stack.transmit(now, &mut self.storage, &mut out) {
            deliver(&out[..length]);
            sent += 1;
        }
        assert!(
            self.stack.next_deadline().is_none_or(|at| at > now),
            "a drained stack has nothing due"
        );
        sent
    }

    fn receive(&mut self, now: u64, frame: &[u8]) {
        self.stack.receive(now, frame, &mut self.storage);
    }

    fn write(&mut self, now: u64, connection: Handle<Connection>, data: &[u8]) {
        let count = self
            .stack
            .write(now, connection, data, &mut self.storage)
            .unwrap();
        assert_eq!(count, data.len(), "the send buffer has room");
    }

    fn read(&mut self, connection: Handle<Connection>) -> Vec<u8> {
        let mut out = vec![0; 8192];
        let count = self
            .stack
            .read(connection, &mut out, &mut self.storage)
            .unwrap();
        out.truncate(count);
        out
    }
}

fn exchange(now: u64, first: &mut Host, second: &mut Host) {
    loop {
        let sent = first.send_all(now, |frame| second.receive(now, frame))
            + second.send_all(now, |frame| first.receive(now, frame));
        if sent == 0 {
            return;
        }
    }
}

// Follows both hosts' timers for a while, so that delayed answers arrive.
fn run(now: &mut u64, duration: u64, first: &mut Host, second: &mut Host) {
    let end = *now + duration;
    loop {
        exchange(*now, first, second);
        let next = [&*first, &*second]
            .iter()
            .filter_map(|host| host.stack.next_deadline())
            .min();
        let Some(next) = next.filter(|&next| next <= end) else {
            *now = end;
            return;
        };
        *now = next;
    }
}

#[test]
fn two_stacks_find_each_other_exchange_bytes_and_forget_the_connection() {
    let (mut client, mut server) = (Host::start(1), Host::start(2));
    let mut now = 0;
    let listener = server.stack.listen(PORT).unwrap();
    let remote = SocketAddrV4::new(interface(2).address, PORT);
    let near = client.stack.connect(now, remote).unwrap();
    let question: Vec<u8> = (0..5000).map(|index| index as u8).collect();
    client.write(now, near, &question);
    run(&mut now, SECOND_NS, &mut client, &mut server);

    let far = server.stack.accept(listener).unwrap().unwrap();
    assert_eq!(server.read(far), question, "the client's bytes arrive");
    server.write(now, far, b"answer");
    client.stack.shutdown(now, near).unwrap();
    run(&mut now, SECOND_NS, &mut client, &mut server);
    assert_eq!(client.read(near), b"answer", "the server's bytes arrive");
    let status = server.stack.connection(far).unwrap().status();
    assert!(status.peer_finished, "the half close arrives");

    server.stack.close(now, far).unwrap();
    run(&mut now, SECOND_NS, &mut client, &mut server);
    let status = client.stack.connection(near).unwrap().status();
    assert_eq!(status.state, State::TimeWait, "both sides have finished");
    client.stack.close(now, near).unwrap();
    assert!(
        client.stack.connection(near).is_err(),
        "a closed handle is stale"
    );
    run(&mut now, 100 * SECOND_NS, &mut client, &mut server);
    for host in [&client, &server] {
        assert_eq!(host.stack.next_deadline(), None, "no timer is left");
    }
}

#[test]
fn a_flood_of_openings_leaves_room_for_a_real_one() {
    let (mut client, mut server) = (Host::start(1), Host::start(2));
    let listener = server.stack.listen(PORT).unwrap();
    let target = Peer {
        hardware: interface(2).hardware,
        address: interface(2).address,
    };
    for index in 0..4 * HALF_OPEN {
        let [high, low] = (index as u16).to_be_bytes();
        let forger = Interface {
            address: Ipv4Address::new(10, 0, high + 1, low.clamp(1, 254)),
            ..interface(3)
        };
        let syn = tcp::Header {
            source_port: 1024 + index as u16,
            destination_port: PORT,
            sequence: index as u32,
            acknowledgment: 0,
            flags: Flags::SYN,
            window: 1024,
            urgent_pointer: 0,
            maximum_segment_size: None,
            window_scale: None,
        };
        let mut frame = [0; FRAME_BYTES];
        let length = forger
            .emit_ipv4(0, target, Protocol::Tcp, &mut frame, |addresses, out| {
                tcp::emit(addresses, syn, &[], out).ok()
            })
            .unwrap();
        server.receive(0, &frame[..length]);
    }
    assert_eq!(
        server.stack.accept(listener),
        Ok(None),
        "an opening alone is not a connection"
    );

    let remote = SocketAddrV4::new(interface(2).address, PORT);
    let near = client.stack.connect(0, remote).unwrap();
    exchange(0, &mut client, &mut server);
    assert!(
        server.stack.accept(listener).unwrap().is_some(),
        "the real opening completes"
    );
    let status = client.stack.connection(near).unwrap().status();
    assert_eq!(status.state, State::Established, "and the client knows");
}

#[test]
fn a_connection_that_finds_the_queue_full_is_accepted_once_another_has_left_it() {
    let (mut client, mut server) = (Host::start(1), Host::start(2));
    let mut now = 0;
    let listener = server.stack.listen(PORT).unwrap();
    let remote = SocketAddrV4::new(interface(2).address, PORT);
    for _ in 0..=BACKLOG {
        client.stack.connect(now, remote).unwrap();
    }
    exchange(now, &mut client, &mut server);
    server.stack.accept(listener).unwrap().unwrap();
    run(&mut now, 2 * SECOND_NS, &mut client, &mut server);
    let waiting = core::iter::from_fn(|| server.stack.accept(listener).unwrap());
    assert_eq!(waiting.count(), BACKLOG, "the late one is among them");
}

#[test]
fn a_reset_reaches_a_neighbour_whose_address_has_expired() {
    let (mut client, mut server) = (Host::start(1), Host::start(2));
    let mut now = 0;
    let listener = server.stack.listen(PORT).unwrap();
    let remote = SocketAddrV4::new(interface(2).address, PORT);
    let near = client.stack.connect(now, remote).unwrap();
    client.write(now, near, b"question");
    run(&mut now, SECOND_NS, &mut client, &mut server);
    let far = server.stack.accept(listener).unwrap().unwrap();
    server.write(now, far, b"answer");
    run(&mut now, 100 * SECOND_NS, &mut client, &mut server);

    server.stack.abort(far).unwrap();
    exchange(now, &mut client, &mut server);
    let status = client.stack.connection(near).unwrap().status();
    assert_eq!(status.state, State::Closed, "the reset arrives");
}
