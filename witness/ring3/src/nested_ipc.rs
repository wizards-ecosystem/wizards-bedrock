use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use native_abi::ring::status;
use native_abi::{Call, message};
use witness_rt::Data;

const OUTER: usize = 0;
const INNER: usize = 1200;
pub(super) const THREAD: u64 = 51;
static SEND: AtomicU64 = AtomicU64::new(0);
static RECEIVE: AtomicU64 = AtomicU64::new(0);
static DATA: AtomicU64 = AtomicU64::new(0);
static READY: AtomicBool = AtomicBool::new(false);
static RELEASE: AtomicBool = AtomicBool::new(false);
static REFUSED: AtomicBool = AtomicBool::new(false);

pub(super) fn setup(send: u64, receive: u64, data: u64) {
    SEND.store(send, Ordering::Release);
    RECEIVE.store(receive, Ordering::Release);
    DATA.store(data, Ordering::Release);
}

fn room(data: &mut Data, at: usize) {
    let mut header = [0; message::ENTRIES_AT];
    header[message::VERSION_AT..][..4].copy_from_slice(&message::VERSION.to_le_bytes());
    header[message::BYTE_CAPACITY..][..4].copy_from_slice(&8u32.to_le_bytes());
    data.write(at, &header);
}

pub(super) fn call(data: &mut Data) -> u64 {
    while !READY.load(Ordering::Acquire) {
        core::hint::spin_loop();
    }
    room(data, OUTER);
    data.write(OUTER + message::BYTES, &1u32.to_le_bytes());
    data.write(OUTER + message::BYTES_AT, &[1]);
    let deadline = witness_rt::call(Call::Uptime, 0).saturating_add(200_000_000);
    let timed = witness_rt::call_with(
        Call::Call,
        [SEND.load(Ordering::Acquire), 0, OUTER as u64, deadline, 0],
    );
    let mut flags = [0; 4];
    data.read(OUTER + message::FLAGS_AT, &mut flags);
    RELEASE.store(true, Ordering::Release);
    if timed != u64::from(status::TIMED_OUT) {
        return 1000 + timed;
    }
    if u32::from_le_bytes(flags) & message::DELIVERED == 0 {
        return 2000 + u64::from(u32::from_le_bytes(flags));
    }
    room(data, OUTER);
    let result = witness_rt::call_with(
        Call::Call,
        [SEND.load(Ordering::Acquire), 0, OUTER as u64, u64::MAX, 0],
    );
    if result != u64::from(status::OK) {
        return 3000 + result;
    }
    if !REFUSED.load(Ordering::Acquire) {
        return 4000;
    }
    0
}

pub(super) fn thread() -> u64 {
    let mut data = Data::mapped(DATA.load(Ordering::Acquire));
    let endpoint = RECEIVE.load(Ordering::Acquire);
    room(&mut data, INNER);
    READY.store(true, Ordering::Release);
    let mut result = witness_rt::call_with(Call::Receive, [endpoint, 0, INNER as u64, u64::MAX, 0]);
    loop {
        if result == u64::from(status::PEER_CLOSED) {
            return 0;
        }
        if result != u64::from(status::OK) {
            witness_rt::exit(5000 + result);
        }
        let mut mode = [0];
        let mut bytes = [0; 4];
        data.read(INNER + message::BYTES, &mut bytes);
        if u32::from_le_bytes(bytes) != 0 {
            data.read(INNER + message::BYTES_AT, &mut mode);
        }
        if mode[0] == 1 {
            while !RELEASE.load(Ordering::Acquire) {
                core::hint::spin_loop();
            }
        } else if RELEASE.load(Ordering::Acquire) {
            let mut flags = [0; 4];
            data.read(INNER + message::FLAGS_AT, &mut flags);
            REFUSED.store(
                u32::from_le_bytes(flags) & message::REPLY_REFUSED != 0,
                Ordering::Release,
            );
            data.write(INNER + message::FLAGS_AT, &0u32.to_le_bytes());
        }
        let mut right = [0; 8];
        data.read(INNER + message::REPLY, &mut right);
        result = witness_rt::call_with(
            Call::ReplyReceive,
            [
                u64::from_le_bytes(right),
                endpoint,
                0,
                INNER as u64,
                u64::MAX,
            ],
        );
    }
}
