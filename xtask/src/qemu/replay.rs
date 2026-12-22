use core::time::Duration;
use std::time::Instant;

use anyhow::{Result, bail, ensure};
use boot_record::{Exit, Record};
use native_abi::witness::replayed::{CALLINGS, REPLAYS, Report, WANDERINGS};
use native_abi::witness::{LOADER_AGREED, SUPERVISOR_AGREED};

use super::{BlockFixture, Control, Event, Installation, Machine, Processors, Remapping, serial};
use crate::cargo::Profile;
use crate::image::{self, Kernel};
use crate::paths::{Paths, REPLAY_BINARY, RunDirectory};

const DEADLINE: Duration = Duration::from_secs(180);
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
        REPLAY_BINARY,
        &run.image(),
        None,
    )?;
    let command = Installation::locate()?.command(
        &run,
        Remapping::Present,
        Processors::Four,
        BlockFixture::ReadOnly,
    )?;
    println!("[xtask] recording five programs and replaying two of them {REPLAYS} times");
    let mut machine = Machine::launch(command, Control::Qmp)?;
    observe(&mut machine)
}

// The kernel's own exit records count the runs; the supervisor compares what no exit shows.
fn observe(machine: &mut Machine) -> Result<()> {
    let deadline = Instant::now() + DEADLINE;
    let mut records = serial::Records::new(REQUIRED);
    let [mut steady, mut failing, mut wandered, mut called] = [const { Vec::new() }; 4];
    loop {
        let line = match machine.next(deadline)? {
            Event::Line(line) => line,
            Event::Exited(status) => bail!("QEMU exited during the replays ({status})"),
            Event::TimedOut => {
                machine.report_hang();
                bail!(
                    "the replays did not finish within {} seconds",
                    DEADLINE.as_secs()
                );
            }
        };
        serial::require_no_panic(&line, "replay")?;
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
            Some(Report::Steady(state)) => steady.push(state),
            Some(Report::Failing(draw)) => failing.push(draw),
            Some(Report::Wandered(state)) => wandered.push(state),
            Some(Report::Called(state)) => called.push(state),
            Some(Report::DigestDiffers(replay)) => {
                bail!("replay {replay} reached the checkpoint with another digest")
            }
            Some(Report::Strayed(replay)) => {
                bail!("replay {replay} did not follow the log it was recorded in")
            }
            Some(Report::Accepted(record)) => {
                bail!("a replay accepted the log with record {record} altered")
            }
            Some(Report::Misplaced(record)) => {
                bail!("a replay did not report the altered record {record} as the one that failed")
            }
            Some(Report::Mended(replay)) => {
                bail!("replay {replay} of the failing run did not fail as it had")
            }
            Some(Report::Unfailing) => bail!("the flaky program never failed"),
            Some(Report::Unseen) => {
                bail!("a replay with another random byte did not get a digest of its own")
            }
            Some(Report::Lost(replay)) => {
                bail!("replay {replay} of the wandering program went on to another state")
            }
            Some(Report::Misled) => {
                bail!(
                    "a replay passed an altered or forged record of a snapshot its world goes on from"
                )
            }
            Some(Report::Foreign) => bail!("an imported snapshot differs from the exported one"),
            Some(Report::Swollen) => {
                bail!("an increment is not much smaller than the whole snapshot")
            }
            Some(Report::Forged) => {
                bail!("an altered increment, or one without its base, was imported")
            }
            Some(Report::Behind) => {
                bail!("a replay that followed a log as it was written reached another state")
            }
            None => {}
        }
    }
    records.require_all("replay")?;
    require_repeats("steady", &steady, REPLAYS as usize + 1)?;
    require_repeats("failing", &failing, REPLAYS as usize + 1)?;
    require_repeats("wandering", &wandered, WANDERINGS)?;
    require_repeats("calling", &called, CALLINGS)?;
    println!("[xtask] every replay ended as recorded and every altered record was found");
    Ok(())
}

fn require_repeats(program: &str, endings: &[u64], runs: usize) -> Result<()> {
    ensure!(
        endings.len() == runs,
        "the {program} program ended {} times, not {runs}",
        endings.len()
    );
    ensure!(
        endings.iter().all(|ending| *ending == endings[0]),
        "the {program} program ended in different states: {endings:012x?}"
    );
    Ok(())
}
