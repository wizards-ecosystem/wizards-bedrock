use core::net::SocketAddrV4;

use crate::queue::Queue;

pub(crate) const RECEIVE_SLOTS: usize = 16;
pub(crate) const SEND_SLOTS: usize = 8;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Datagram {
    pub(crate) remote: SocketAddrV4,
    pub(crate) length: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Outgoing {
    datagram: Datagram,
    order: u64,
    // Its neighbour has been asked for and has not answered.
    waiting: bool,
}

// Datagrams leave in order, but one whose neighbour is silent does not hold back the others.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Outbox {
    entries: [Option<Outgoing>; SEND_SLOTS],
    order: u64,
}

impl Outbox {
    const EMPTY: Self = Self {
        entries: [None; SEND_SLOTS],
        order: 0,
    };

    pub(crate) fn is_empty(&self) -> bool {
        self.entries.iter().all(Option::is_none)
    }

    // The slot for the bytes, and whether a waiting datagram was lost for it.
    pub(crate) fn push(&mut self, datagram: Datagram) -> Option<(usize, bool)> {
        let free = self.entries.iter().position(Option::is_none);
        let slot = free.or_else(|| self.oldest(|entry| entry.waiting))?;
        self.entries[slot] = Some(Outgoing {
            datagram,
            order: self.order,
            waiting: false,
        });
        self.order += 1;
        Some((slot, free.is_none()))
    }

    // Makes every datagram a candidate again.
    pub(crate) fn reconsider(&mut self) {
        for entry in self.entries.iter_mut().flatten() {
            entry.waiting = false;
        }
    }

    pub(crate) fn next(&self) -> Option<(usize, Datagram)> {
        let slot = self.oldest(|entry| !entry.waiting)?;
        self.entries[slot].map(|entry| (slot, entry.datagram))
    }

    pub(crate) fn wait(&mut self, slot: usize) {
        if let Some(entry) = &mut self.entries[slot] {
            entry.waiting = true;
        }
    }

    pub(crate) fn remove(&mut self, slot: usize) {
        self.entries[slot] = None;
    }

    fn oldest(&self, matches: impl Fn(&Outgoing) -> bool) -> Option<usize> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(slot, entry)| {
                entry
                    .as_ref()
                    .filter(|entry| matches(entry))
                    .map(|entry| (entry.order, slot))
            })
            .min()
            .map(|(_, slot)| slot)
    }
}

// A bound UDP port.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Socket {
    pub(crate) port: u16,
    pub(crate) received: Queue<Datagram, RECEIVE_SLOTS>,
    pub(crate) sending: Outbox,
    // Its program has let go; it stays until what was accepted for sending has gone.
    pub(crate) unbound: bool,
}

impl Socket {
    pub(crate) const fn new(port: u16) -> Self {
        Self {
            port,
            received: Queue::EMPTY,
            sending: Outbox::EMPTY,
            unbound: false,
        }
    }
}
