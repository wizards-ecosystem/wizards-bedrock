#![no_std]
#![no_main]
// Denied, since `forbid` would refuse the `#[allow(unsafe_code)]` glue `witness_rt::entry!` expands.
#![deny(unsafe_code)]

mod boot_program;
mod ebpf;
mod event;
mod gate;
mod network_client;
mod network_driver;
mod network_echo;
mod network_filter;
mod network_hostile;
mod network_link;
mod network_poll;
mod network_session;
mod network_setup;
mod network_share;
mod network_sockets;
mod network_stack;
mod network_supervisor;
mod nic;
mod packet;
mod queue_pages;
mod world_metrics;
mod worlds;

use native_abi::witness::behaviour::SUPERVISOR;
use native_abi::witness::echoed::Report;
use witness_rt::Entry;

use boot_program::Failure;

witness_rt::entry!(start);

witness_rt::thread_entry!(serve_card);

const VIRTIO_DRIVER: u64 = 0x4e45_5401;
const E1000E_DRIVER: u64 = 0x4e45_5402;
const STACK: u64 = 0x4e45_5403;
const ECHO: u64 = 0x4e45_5404;
const FIRST_ECHO: u64 = 0x4e45_5405;
const NEXT_ECHO: u64 = 0x4e45_5406;
const FLOOD: u64 = 0x4e45_5407;
const BREACH: u64 = 0x4e45_5408;

fn start(entry: &Entry) -> u64 {
    let result = match entry.argument() {
        SUPERVISOR => network_supervisor::run(entry),
        VIRTIO_DRIVER | E1000E_DRIVER => network_driver::run(entry),
        STACK => network_stack::run(entry),
        ECHO => network_echo::run(entry),
        FIRST_ECHO => network_echo::run_first(entry),
        NEXT_ECHO => network_echo::run_next(entry),
        FLOOD => network_hostile::flood(entry),
        BREACH => network_hostile::break_rules(entry),
        // A program the supervisor started only to say this.
        report if Report::decode(report).is_some() => Ok(report),
        _ => Err(Failure::Entry),
    };
    result.unwrap_or_else(Failure::exit_status)
}

fn serve_card(role: u64) -> u64 {
    network_driver::thread(role)
}
