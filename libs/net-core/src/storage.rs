use crate::connection::Capacity;
use crate::datagram::{RECEIVE_SLOTS, SEND_SLOTS};
use crate::wire::{ethernet, ipv4, udp};

pub const CONNECTIONS: usize = 64;
pub const DATAGRAM_SOCKETS: usize = 8;
pub const SEND_BYTES: usize = 32 << 10;
pub const RECEIVE_BYTES: usize = 32 << 10;

const PACKET_BYTES: usize = 1500;
pub const FRAME_BYTES: usize = ethernet::HEADER_BYTES + PACKET_BYTES;
pub const DATAGRAM_BYTES: usize = PACKET_BYTES - ipv4::HEADER_BYTES - udp::HEADER_BYTES;

pub(crate) const CAPACITY: Capacity = Capacity {
    send: SEND_BYTES,
    receive: RECEIVE_BYTES,
};
pub(crate) const ECHOES: usize = 4;

const CONNECTION_BYTES: usize = SEND_BYTES + RECEIVE_BYTES;
const ECHO_START: usize = CONNECTIONS * CONNECTION_BYTES;
const DATAGRAM_START: usize = ECHO_START + ECHOES * DATAGRAM_BYTES;
const SOCKET_BYTES: usize = (RECEIVE_SLOTS + SEND_SLOTS) * DATAGRAM_BYTES;

pub const STORAGE_BYTES: usize = DATAGRAM_START + DATAGRAM_SOCKETS * SOCKET_BYTES;

// The bytes of every buffer of one stack. The caller keeps them and passes them to each call.
pub type Storage = [u8; STORAGE_BYTES];
pub type Frame = [u8; FRAME_BYTES];

pub(crate) struct Buffers<'a> {
    pub(crate) send: &'a mut [u8],
    pub(crate) receive: &'a mut [u8],
}

pub(crate) fn connection(storage: &mut Storage, index: usize) -> Option<Buffers<'_>> {
    let (areas, _) = storage[..ECHO_START].as_chunks_mut::<CONNECTION_BYTES>();
    let (send, receive) = areas.get_mut(index)?.split_at_mut(SEND_BYTES);
    Some(Buffers { send, receive })
}

pub(crate) fn echo(storage: &mut Storage, slot: usize) -> &mut [u8] {
    &mut storage[ECHO_START + slot * DATAGRAM_BYTES..][..DATAGRAM_BYTES]
}

pub(crate) fn received(storage: &mut Storage, socket: usize, slot: usize) -> &mut [u8] {
    let start = DATAGRAM_START + socket * SOCKET_BYTES;
    &mut storage[start + slot * DATAGRAM_BYTES..][..DATAGRAM_BYTES]
}

pub(crate) fn sending(storage: &mut Storage, socket: usize, slot: usize) -> &mut [u8] {
    received(storage, socket, RECEIVE_SLOTS + slot)
}
