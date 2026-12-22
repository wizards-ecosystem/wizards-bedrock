use core::net::SocketAddrV4;

use crate::queue::Queue;

pub(crate) const RECEIVE_SLOTS: usize = 16;
pub(crate) const SEND_SLOTS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Datagram {
    pub(crate) remote: SocketAddrV4,
    pub(crate) length: usize,
}

// A bound UDP port.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Socket {
    pub(crate) port: u16,
    pub(crate) received: Queue<Datagram, RECEIVE_SLOTS>,
    pub(crate) sending: Queue<Datagram, SEND_SLOTS>,
}

impl Socket {
    pub(crate) const fn new(port: u16) -> Self {
        Self {
            port,
            received: Queue::EMPTY,
            sending: Queue::EMPTY,
        }
    }
}
