#![no_std]
#![no_main]
// Denied, since `forbid` would refuse the `#[allow(unsafe_code)]` glue `witness_rt::entry!` expands.
#![deny(unsafe_code)]

mod boot_program;
mod box_manager;
mod box_media;
mod box_monitor;
mod box_network;
mod event;
mod mailbox;
mod packet;
mod queue_pages;
mod worlds;

use native_abi::Call;
use native_abi::ring::Opcode;
use native_abi::witness::behaviour::SUPERVISOR;
use native_abi::witness::boxes::Report;
use witness_rt::Entry;

use boot_program::Failure;

witness_rt::entry!(start);

witness_rt::thread_entry!(serve_network);

const MEDIA: u64 = 0x424f_5801;
const MONITOR: u64 = 0x424f_5802;
const VIRTIO_NETWORK: u64 = 0x424f_5803;
const E1000E_NETWORK: u64 = 0x424f_5804;

const MILLISECOND: u64 = 1_000_000;

fn start(entry: &Entry) -> u64 {
    let argument = entry.argument();
    if Report::decode(argument).is_some() {
        return argument;
    }
    let result = match argument {
        SUPERVISOR => box_manager::run(entry),
        MEDIA => box_media::run(entry),
        MONITOR => box_monitor::run(entry),
        VIRTIO_NETWORK | E1000E_NETWORK => box_network::run(entry),
        _ => Err(Failure::Entry),
    };
    result.unwrap_or_else(Failure::exit_status)
}

fn serve_network(role: u64) -> u64 {
    box_network::thread(role)
}

fn uptime() -> u64 {
    witness_rt::call(Call::Uptime, 0)
}

// A call that answers a count, or a negative status that `opcode` names in the failure.
fn call(call: Call, opcode: Opcode, arguments: [u64; 5]) -> Result<u64, Failure> {
    let answer = witness_rt::call_with(call, arguments).cast_signed();
    if answer < 0 {
        return Err(Failure::Refused(opcode, answer.unsigned_abs() as u32));
    }
    Ok(answer.cast_unsigned())
}
