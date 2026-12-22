use native_abi::Rights;
use native_abi::ring::{Opcode, Submission, status};
use net_core::stack::{self, CONNECTIONS, Connection, Handle, Listener, Stack, Storage};
use socket_abi::{Claim, Refusal, TEXT_BYTES};
use witness_rt::Data;

use crate::boot_program::{Failure, Session};
use crate::network_poll::poll_packet;
use crate::network_setup::Copies;
use crate::packet::send_packet;

pub(super) const LISTENERS: usize = 3;
// What a listener's endpoint holds unread, so a claim of a program that reads always fits.
const CLAIMS: usize = 16;
const CLAIM_LIFE_NS: u64 = 10_000_000_000;

const WORDS: usize = 32;
const WORD_BYTES: usize = size_of::<u64>();

// The kernel's side of the stack's process: its ring, its buffer and random words drawn ahead.
pub(super) struct System {
    pub(super) session: Session,
    pub(super) data: Data,
    words: [[u8; WORD_BYTES]; WORDS],
    left: usize,
}

impl System {
    pub(super) const fn new(session: Session, data: Data) -> Self {
        Self {
            session,
            data,
            words: [[0; WORD_BYTES]; WORDS],
            left: 0,
        }
    }

    pub(super) fn random(&mut self) -> Result<[u8; WORD_BYTES], Failure> {
        if self.left == 0 {
            let bytes = self.words.as_flattened_mut();
            let request = Submission::simple(Opcode::Random, 0, 0);
            self.session
                .submit(request.bytes(0, 0, bytes.len() as u32))?;
            self.data.read(0, bytes);
            self.left = WORDS;
        }
        self.left -= 1;
        Ok(self.words[self.left])
    }

    pub(super) fn close(&mut self, handle: u64) -> Result<(), Failure> {
        self.session.simple(Opcode::Close, handle).map(|_| ())
    }
}

// What every step of one pass over one tenant works with.
pub(super) struct Turn<'a> {
    pub(super) now: u64,
    pub(super) storage: &'a mut Storage,
    pub(super) system: &'a mut System,
    pub(super) copies: &'a mut Copies,
    pub(super) text: &'a mut [u8; TEXT_BYTES],
}

// A connection its listener's holder was told of and nobody has adopted.
#[derive(Clone, Copy)]
struct Waiting {
    connection: Handle<Connection>,
    word: u64,
    listener: usize,
    expires: u64,
}

#[derive(Clone, Copy)]
struct Listening {
    listener: Handle<Listener>,
    endpoint: u64,
}

// The sockets of one tenant that belong to no session.
pub(super) struct Sockets {
    pub(super) stack: Stack,
    waiting: [Option<Waiting>; CONNECTIONS],
    listening: [Option<Listening>; LISTENERS],
}

pub(super) fn stale(_: stack::Error) -> Failure {
    Failure::Child
}

impl Sockets {
    pub(super) const VACANT: Self = Self {
        stack: Stack::VACANT,
        waiting: [None; CONNECTIONS],
        listening: [None; LISTENERS],
    };

    // Opens the port and sends the program the endpoint its connections will come to.
    pub(super) fn listen(
        &mut self,
        port: u16,
        channel: u64,
        system: &mut System,
    ) -> Result<Result<(), Refusal>, Failure> {
        let mut opened = self.open(port);
        if opened.is_err() {
            self.sweep(system)?;
            opened = self.open(port);
        }
        let (slot, listener) = match opened {
            Ok(opened) => opened,
            Err(refusal) => return Ok(Err(refusal)),
        };
        match give_endpoint(port, channel, system) {
            Ok(endpoint) => {
                self.listening[slot] = Some(Listening { listener, endpoint });
                Ok(Ok(()))
            }
            Err(_) => {
                self.stack.stop_listening(listener).map_err(stale)?;
                Ok(Err(Refusal::Full))
            }
        }
    }

    fn open(&mut self, port: u16) -> Result<(usize, Handle<Listener>), Refusal> {
        let slot = self
            .listening
            .iter()
            .position(Option::is_none)
            .ok_or(Refusal::Full)?;
        let listener = self.stack.listen(port).map_err(|error| match error {
            stack::Error::Port => Refusal::Port,
            _ => Refusal::Full,
        })?;
        Ok((slot, listener))
    }

    // Ends every listener whose endpoint nobody holds any more.
    pub(super) fn sweep(&mut self, system: &mut System) -> Result<(), Failure> {
        for slot in 0..LISTENERS {
            let Some(Listening { endpoint, .. }) = self.listening[slot] else {
                continue;
            };
            let held = poll_packet::<0, 0>(&mut system.session, &mut system.data, endpoint);
            if !matches!(held, Ok(None)) {
                self.stop(slot, system)?;
            }
        }
        Ok(())
    }

    // Resets every connection of the listener that no session has adopted.
    fn stop(&mut self, slot: usize, system: &mut System) -> Result<(), Failure> {
        let Some(Listening { listener, endpoint }) = self.listening[slot].take() else {
            return Ok(());
        };
        self.stack.stop_listening(listener).map_err(stale)?;
        self.drop_waiting(|waiting| waiting.listener == slot)?;
        system.close(endpoint)
    }

    fn drop_waiting(&mut self, matches: impl Fn(&Waiting) -> bool) -> Result<bool, Failure> {
        let mut dropped = false;
        for slot in &mut self.waiting {
            if let Some(waiting) = slot.take_if(|waiting| matches(waiting)) {
                self.stack.abort(waiting.connection).map_err(stale)?;
                dropped = true;
            }
        }
        Ok(dropped)
    }

    // Whatever is wrong with the claim, the answer is the same.
    pub(super) fn adopt(&mut self, claim: Claim) -> Option<Handle<Connection>> {
        self.waiting
            .get_mut(claim.index as usize)?
            .take_if(|waiting| {
                waiting.connection.generation() == claim.generation && waiting.word == claim.word
            })
            .map(|waiting| waiting.connection)
    }

    pub(super) fn expire(&mut self, now: u64) -> Result<bool, Failure> {
        self.drop_waiting(|waiting| waiting.expires <= now)
    }

    pub(super) fn next_expiry(&self) -> u64 {
        let waiting = self.waiting.iter().flatten();
        waiting.map(|it| it.expires).min().unwrap_or(u64::MAX)
    }

    // Sends a claim for each connection that waits, and answers whether there was one.
    pub(super) fn offer(&mut self, now: u64, system: &mut System) -> Result<bool, Failure> {
        let mut offered = false;
        for slot in 0..LISTENERS {
            let Some(Listening { listener, endpoint }) = self.listening[slot] else {
                continue;
            };
            let waiting = self.waiting.iter().flatten();
            let mut waiting = waiting.filter(|it| it.listener == slot).count();
            while waiting < CLAIMS
                && let Some(connection) = self.stack.accept(listener).map_err(stale)?
            {
                let word = u64::from_le_bytes(system.random()?);
                let claim = Claim {
                    index: connection.index() as u32,
                    generation: connection.generation(),
                    word,
                };
                let sent = send_packet(
                    &mut system.session,
                    &mut system.data,
                    endpoint,
                    &claim.encode(),
                    &[],
                );
                if sent.is_ok() {
                    self.waiting[connection.index()] = Some(Waiting {
                        connection,
                        word,
                        listener: slot,
                        expires: now.saturating_add(CLAIM_LIFE_NS),
                    });
                    waiting += 1;
                    offered = true;
                    continue;
                }
                self.stack.abort(connection).map_err(stale)?;
                // Full when its holder has left expired claims unread, and busy while it moves.
                if !matches!(sent, Err(Failure::Refused(_, status::FULL | status::BUSY))) {
                    self.stop(slot, system)?;
                    break;
                }
            }
        }
        Ok(offered)
    }
}

// Answers the end the stack keeps. The program's cannot write, so it can only be read or closed.
fn give_endpoint(port: u16, channel: u64, system: &mut System) -> Result<u64, Failure> {
    let pair = system.session.simple(Opcode::ChannelCreate, 0)?;
    let theirs = (pair.extra, Rights::TRANSFER.union(Rights::READ));
    let port = port.to_le_bytes();
    let sent = send_packet(
        &mut system.session,
        &mut system.data,
        channel,
        &port,
        &[theirs],
    );
    if sent.is_err() {
        system.close(pair.extra)?;
        system.close(pair.value)?;
    }
    sent.map(|()| pair.value)
}
