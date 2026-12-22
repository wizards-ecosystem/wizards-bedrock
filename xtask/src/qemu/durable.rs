use core::time::Duration;
use std::time::Instant;

use anyhow::{Result, bail};
use boot_record::{Exit, Record};
use native_abi::witness::durable::{Loss, Report};
use native_abi::witness::{LOADER_AGREED, SUPERVISOR_AGREED};

use super::{BlockFixture, Control, Event, Installation, Machine, Processors, Remapping, serial};
use crate::cargo::Profile;
use crate::image::{self, Kernel};
use crate::paths::{DURABLE_BINARY, Paths, RunDirectory};

const DEADLINE: Duration = Duration::from_secs(900);
const REQUIRED: &[Record] = &[
    serial::FULL_PROTECTIONS,
    Record::Exit(Exit {
        status: SUPERVISOR_AGREED,
    }),
];

pub(crate) fn check(paths: &Paths) -> Result<()> {
    let run = RunDirectory::create(paths)?;
    image::build_with_program(
        paths,
        Profile::Release,
        Kernel::Shipped,
        DURABLE_BINARY,
        &run.image(),
        None,
    )?;
    let command = Installation::locate()?.command(
        &run,
        Remapping::Present,
        Processors::Four,
        BlockFixture::ReadOnly,
    )?;
    println!("[xtask] killing a TCP server's world in the middle of each stream");
    let mut machine = Machine::launch(command, Control::Qmp)?;
    observe(&mut machine)
}

fn observe(machine: &mut Machine) -> Result<()> {
    let deadline = Instant::now() + DEADLINE;
    let mut records = serial::Records::new(REQUIRED);
    loop {
        let line = match machine.next(deadline)? {
            Event::Line(line) => line,
            Event::Exited(status) => bail!("QEMU exited during the streams ({status})"),
            Event::TimedOut => {
                machine.report_hang();
                bail!(
                    "the streams did not finish within {} seconds",
                    DEADLINE.as_secs()
                );
            }
        };
        serial::require_no_panic(&line, "durable world")?;
        let Some(record) = serial::read_record(&line)? else {
            continue;
        };
        records.observe(record);
        let Record::Exit(exit) = record else {
            continue;
        };
        if exit.status == LOADER_AGREED {
            break;
        }
        match Report::decode(exit.status) {
            Some(Report::Served(_)) | None => {}
            Some(Report::Lost(loss, rounds)) => {
                println!(
                    "[xtask] {rounds} rounds lost the primary {}",
                    describe(loss)
                );
            }
            Some(Report::HotDelay(mean)) => print_delay("that followed", mean),
            Some(Report::WarmDelay(mean)) => print_delay("yet to start", mean),
            Some(broken) => bail!("the gateway found a claim broken: {broken:?}"),
        }
    }
    records.require_all("durable world")?;
    println!("[xtask] every stream went on without a reset and every joined log replayed");
    Ok(())
}

fn describe(loss: Loss) -> &'static str {
    match loss {
        Loss::Unlogged => "before the copied log held the request",
        Loss::Unanswered => "between the request's record and its answer",
        Loss::Unreleased => "between the answer and its release",
        Loss::Idle => "between two requests",
    }
}

fn print_delay(standby: &str, mean_ns: u64) {
    println!(
        "[xtask] a frame waited {} us on average for the copy of a standby {standby}",
        mean_ns / 1000
    );
}
