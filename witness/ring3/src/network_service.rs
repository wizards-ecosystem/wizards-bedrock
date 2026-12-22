#![no_std]
#![no_main]
// Denied, since `forbid` would refuse the `#[allow(unsafe_code)]` glue `witness_rt::entry!` expands.
#![deny(unsafe_code)]

mod boot_program;
mod event;
mod gate;
mod network_driver;
mod network_link;
mod network_peer;
mod network_setup;
mod network_supervisor;
mod nic;
mod packet;
mod queue_pages;
mod worlds;

use native_abi::witness::behaviour::SUPERVISOR;
use witness_rt::Entry;

use boot_program::Failure;

witness_rt::entry!(start);

witness_rt::thread_entry!(serve_card);

const VIRTIO_DRIVER: u64 = 0x4e45_5401;
const E1000E_DRIVER: u64 = 0x4e45_5402;
const PEER: u64 = 0x4e45_5403;

fn start(entry: &Entry) -> u64 {
    let result = match entry.argument() {
        SUPERVISOR => network_supervisor::run(entry),
        VIRTIO_DRIVER | E1000E_DRIVER => network_driver::run(entry),
        PEER => network_peer::run(entry),
        _ => Err(Failure::Entry),
    };
    result.unwrap_or_else(Failure::exit_status)
}

fn serve_card(role: u64) -> u64 {
    network_driver::thread(role)
}
