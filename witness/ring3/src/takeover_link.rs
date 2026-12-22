use net_core::stack::{Connection, Handle, SEND_BYTES};
use takeover::wire::{Fault, MESSAGE_BYTES, Message};

use crate::takeover_host::Host;

// The connection carries nothing more, or carried what no peer of this program sends.
pub(super) struct Broken;

// One end of the connection between a holder and its standby, a whole message at a time.
pub(super) struct Link {
    connection: Option<Handle<Connection>>,
    leaving: &'static mut [u8; MESSAGE_BYTES],
    left: usize,
    length: usize,
    coming: &'static mut [u8; MESSAGE_BYTES],
    filled: usize,
    taken: usize,
}

impl Link {
    pub(super) const fn over(
        leaving: &'static mut [u8; MESSAGE_BYTES],
        coming: &'static mut [u8; MESSAGE_BYTES],
    ) -> Self {
        Self {
            connection: None,
            leaving,
            left: 0,
            length: 0,
            coming,
            filled: 0,
            taken: 0,
        }
    }

    pub(super) fn open(&mut self, connection: Handle<Connection>, host: &mut Host) {
        self.close(host);
        self.connection = Some(connection);
    }

    pub(super) fn close(&mut self, host: &mut Host) {
        if let Some(connection) = self.connection.take() {
            host.abort(connection);
        }
        self.left = 0;
        self.length = 0;
        self.filled = 0;
        self.taken = 0;
    }

    // Whether the last message has gone to the stack, so that the next one can be given.
    pub(super) fn is_free(&mut self, now: u64, host: &mut Host) -> Result<bool, Broken> {
        let connection = self.connection.ok_or(Broken)?;
        if host.room(connection).ok_or(Broken)? != 0 && self.left < self.length {
            let bytes = &self.leaving[self.left..self.length];
            self.left += host.write(now, connection, bytes).ok_or(Broken)?;
        }
        Ok(self.left == self.length)
    }

    // Whether the peer has acknowledged all that was sent.
    pub(super) fn is_drained(&self, host: &Host) -> bool {
        let room = self.connection.and_then(|connection| host.room(connection));
        self.left == self.length && room == Some(SEND_BYTES)
    }

    // For a free link.
    pub(super) fn send(
        &mut self,
        now: u64,
        host: &mut Host,
        message: Message<'_>,
    ) -> Result<(), Broken> {
        self.length = message.encode(self.leaving).ok_or(Broken)?;
        self.left = 0;
        self.is_free(now, host).map(|_| ())
    }

    pub(super) fn next(&mut self, host: &mut Host) -> Result<Option<Message<'_>>, Broken> {
        let connection = self.connection.ok_or(Broken)?;
        self.coming.copy_within(self.taken..self.filled, 0);
        self.filled -= self.taken;
        self.taken = 0;
        let into = &mut self.coming[self.filled..];
        // What a peer sent before it ended the connection still counts.
        let read = host.read(connection, into).ok_or(Broken)?;
        self.filled += read;
        match Message::prefix(&self.coming[..self.filled]) {
            Ok((message, rest)) => {
                self.taken = self.filled - rest.len();
                Ok(Some(message))
            }
            Err(Fault::Short) if read == 0 && host.room(connection).is_none() => Err(Broken),
            Err(Fault::Short) => Ok(None),
            Err(Fault::Malformed) => Err(Broken),
        }
    }
}
