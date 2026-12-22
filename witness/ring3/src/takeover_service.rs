#![no_std]
#![no_main]
// Denied, since `forbid` would refuse the `#[allow(unsafe_code)]` glue `witness_rt::entry!` expands.
#![deny(unsafe_code)]

mod boot_program;
mod durable_link;
mod durable_server;
#[expect(dead_code, reason = "no receiver here has a filter")]
mod ebpf;
mod event;
mod gate;
mod network_driver;
#[expect(dead_code, reason = "no receiver here has a filter")]
mod network_filter;
#[expect(dead_code, reason = "only the driver shares memory with this program")]
mod network_link;
#[expect(dead_code, reason = "no supervisor gives orders here")]
mod network_setup;
mod nic;
mod packet;
mod queue_pages;
#[expect(dead_code, reason = "a world here is captured in steps of its own")]
mod recording;
#[expect(dead_code, reason = "a replay here is handed its log in parts")]
mod replaying;
mod spawn;
mod takeover_card;
mod takeover_history;
mod takeover_host;
mod takeover_link;
mod takeover_machine;
mod takeover_primary;
mod takeover_standby;
mod takeover_stream;
mod takeover_wait;
mod takeover_withheld;
mod takeover_world;
mod worlds;

use native_abi::witness::behaviour::SUPERVISOR;
use native_abi::witness::takeover::Report;
use witness_rt::Entry;

use boot_program::Failure;

witness_rt::entry!(start);

witness_rt::thread_entry!(serve_card);

const VIRTIO_DRIVER: u64 = 0x544b_5601;
const E1000E_DRIVER: u64 = 0x544b_5602;
const MACHINE: u64 = 0x544b_5603;
const SERVER: u64 = 0x544b_5604;

fn start(entry: &Entry) -> u64 {
    let result = match entry.argument() {
        SUPERVISOR => durable_link::launch(entry, MACHINE),
        VIRTIO_DRIVER | E1000E_DRIVER => network_driver::run(entry),
        MACHINE => takeover_machine::run(entry),
        SERVER => durable_server::run(entry, takeover_host::SERVICE),
        // A program the machine started only to say this.
        report if Report::decode(report).is_some() => Ok(report),
        _ => Err(Failure::Entry),
    };
    result.unwrap_or_else(Failure::exit_status)
}

fn serve_card(role: u64) -> u64 {
    network_driver::thread(role)
}
