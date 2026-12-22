use core::time::Duration;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use boot_record::{Record, RecoveredPanic};
use native_abi::witness::{LOADER_AGREED, crash_log};
use panic_record::{COMPLETE_LINE, OPEN_PREFIX};

use super::serial::{read_record, require_no_panic};
use super::{BlockFixture, Control, Event, Installation, Machine, Processors, Remapping};
use crate::paths::RunDirectory;
use crate::sha256;

const BOOT_TIMEOUT: Duration = Duration::from_secs(180);
const PROBE: &str = "crash-probe: ring 3 is up";

pub(crate) fn crash_log_check(run: &RunDirectory) -> Result<()> {
    let command = Installation::locate()?.command(
        run,
        Remapping::Present,
        Processors::Two,
        BlockFixture::ReadOnly,
    )?;
    println!("[xtask] booting the crash probe");
    let mut machine = Machine::launch(command, Control::Qmp)?;
    let text = until_panic(&mut machine)?;
    println!("[xtask] resetting the machine with its memory kept");
    machine.qmp()?.reset()?;
    until_handed_over(&mut machine, &text)?;
    println!("[xtask] the second boot reported the panic and ring 3 read the same text");
    Ok(())
}

// The panic as the kernel stores it: the serial record without its level and completion.
fn until_panic(machine: &mut Machine) -> Result<String> {
    let deadline = Instant::now() + BOOT_TIMEOUT;
    let mut text = None;
    loop {
        let line = next_line(machine, deadline, "store its panic")?;
        if let Some((_, rest)) = line.split_once(OPEN_PREFIX) {
            ensure!(rest.contains(PROBE), "an unexpected panic: {line}");
            text = Some(format!("thread '{rest}"));
        }
        if line == COMPLETE_LINE {
            return text.context("the panic record ended before it began");
        }
        ensure!(
            !matches!(read_record(&line)?, Some(Record::RecoveredPanic(_))),
            "the first boot recovered a panic from fresh memory"
        );
    }
}

fn until_handed_over(machine: &mut Machine, text: &str) -> Result<()> {
    let deadline = Instant::now() + BOOT_TIMEOUT;
    let expected = RecoveredPanic {
        sequence: 1,
        bytes: text.len(),
    };
    let mut handed_text = String::new();
    let mut traced = 0;
    let (mut reported, mut shown, mut handed) = (false, false, false);
    loop {
        let line = next_line(machine, deadline, "hand the panic to ring 3")?;
        require_no_panic(&line, "second crash probe")?;
        if let Some(logged) = line.strip_prefix("[warn ] crash-log: ") {
            if shown {
                handed_text.push('\n');
                traced += 1;
            } else {
                ensure!(logged == text, "the second boot logged a different text");
                shown = true;
            }
            handed_text.push_str(logged);
        }
        match read_record(&line)? {
            Some(Record::RecoveredPanic(recovered)) => {
                ensure!(
                    recovered == expected,
                    "the second boot recovered {recovered:?} instead of {expected:?}"
                );
                reported = true;
            }
            Some(Record::Exit(exit)) if crash_log::is_agreed(exit.status) => {
                ensure!(
                    exit.status == crash_log::agreed(&sha256::digest(handed_text.as_bytes())),
                    "ring 3 read a different text"
                );
                handed = true;
            }
            Some(Record::Exit(exit)) if exit.status == LOADER_AGREED => {
                ensure!(reported, "the second boot wrote no recovered-panic record");
                ensure!(shown, "the second boot never logged the text");
                ensure!(traced != 0, "the panic kept no trace record");
                ensure!(handed, "ring 3 never read the crash log");
                return Ok(());
            }
            _ => {}
        }
    }
}

fn next_line(machine: &mut Machine, deadline: Instant, goal: &str) -> Result<String> {
    match machine.next(deadline).context("reading the crash probe")? {
        Event::Line(line) => Ok(line),
        Event::Exited(status) => {
            bail!("QEMU exited before the crash probe could {goal} ({status})")
        }
        Event::TimedOut => bail!("the crash probe did not {goal}"),
    }
}
