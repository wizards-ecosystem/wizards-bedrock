#![no_std]
#![no_main]
// Denied, since `forbid` would refuse the `#[allow(unsafe_code)]` glue `witness_rt::entry!` expands.
#![deny(unsafe_code)]

mod boot_program;
mod recording;
mod replay_follower;
mod replay_onward;
mod replay_programs;
mod replay_supervisor;
mod replaying;
mod spawn;
#[expect(dead_code, reason = "every world here has the size of a frozen one")]
mod worlds;

use native_abi::message;
use native_abi::witness::behaviour::{CALLING, FLAKY, STEADY, STRAYING, SUPERVISOR, WANDERING};
use witness_rt::{Data, Entry};

use boot_program::Failure;

witness_rt::entry!(start);

fn start(entry: &Entry) -> u64 {
    let result = match entry.argument() {
        SUPERVISOR => replay_supervisor::run(entry),
        STEADY => replay_programs::steady(entry),
        FLAKY => replay_programs::flaky(entry),
        CALLING => replay_programs::ask(entry),
        STRAYING => replay_programs::stray(entry),
        WANDERING => replay_programs::wander(entry),
        _ => Err(Failure::Entry),
    };
    result.unwrap_or_else(Failure::exit_status)
}

// A descriptor without handles; `field` is where its byte count or capacity goes.
fn describe(data: &mut Data, field: usize, bytes: usize) {
    let mut header = [0; message::ENTRIES_AT];
    header[message::VERSION_AT..][..4].copy_from_slice(&message::VERSION.to_le_bytes());
    header[field..][..4].copy_from_slice(&(bytes as u32).to_le_bytes());
    data.write(0, &header);
}
