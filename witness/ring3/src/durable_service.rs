#![no_std]
#![no_main]
// Denied, since `forbid` would refuse the `#[allow(unsafe_code)]` glue `witness_rt::entry!` expands.
#![deny(unsafe_code)]

mod boot_program;
mod durable_client;
mod durable_gateway;
mod durable_link;
mod durable_server;
#[expect(dead_code, reason = "a frame's length is not known before it is read")]
mod packet;
mod recording;
mod replaying;
mod spawn;
#[expect(dead_code, reason = "every world here is a server of one size")]
mod worlds;

use native_abi::witness::behaviour::SUPERVISOR;
use native_abi::witness::durable::Report;
use witness_rt::Entry;

use boot_program::Failure;

witness_rt::entry!(start);

const GATEWAY: u64 = 0x4455_5201;
const SERVER: u64 = 0x4455_5202;

fn start(entry: &Entry) -> u64 {
    let result = match entry.argument() {
        SUPERVISOR => durable_link::launch(entry, GATEWAY),
        GATEWAY => durable_gateway::run(entry),
        SERVER => durable_server::run(entry, durable_client::SERVER),
        // A program the gateway started only to say this.
        report if Report::decode(report).is_some() => Ok(report),
        _ => Err(Failure::Entry),
    };
    result.unwrap_or_else(Failure::exit_status)
}
