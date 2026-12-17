use core::time::Duration;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use boot_record::{Fact, Processors as BootProcessors, Record};

use super::serial::{self, FULL_PROTECTIONS, SELFTEST_PASSED};
use super::{BlockFixture, Control, Event, Installation, Machine, Processors, Remapping};
use crate::cargo::Profile;
use crate::image::{self, Kernel};
use crate::paths::{Paths, RunDirectory};

const DEADLINE: Duration = Duration::from_secs(120);
pub(crate) const VMX_SMOKE_PASSED: &str =
    "[info ] vmx-smoke: real-mode and long-mode exits verified";

pub(crate) fn vmx_smoke(paths: &Paths) -> Result<()> {
    require_kvm()?;
    let installation = Installation::locate()?.nested();
    let run = RunDirectory::create(paths)?;
    image::build(
        paths,
        Profile::Release,
        Kernel::VmxSmoke,
        &run.image(),
        None,
    )?;
    let mut command = installation.command(
        &run,
        Remapping::Present,
        Processors::One,
        BlockFixture::ReadOnly,
    )?;
    command.args(["-device", "isa-debug-exit,iobase=0xf4,iosize=0x04"]);
    let mut machine = Machine::launch(command, Control::Qmp)?;
    let deadline = Instant::now() + DEADLINE;
    let mut expected_exit = false;
    let mut verdict = None;
    let mut dma_fence = false;
    let mut protections = false;
    let mut processor = false;
    loop {
        match machine.next(deadline)? {
            Event::Line(line) => {
                serial::require_no_panic(&line, "VMX smoke")?;
                if line == VMX_SMOKE_PASSED {
                    ensure!(!expected_exit, "duplicate VMX exit confirmation");
                    expected_exit = true;
                }
                match serial::read_record(&line)? {
                    Some(Record::Fact(Fact::DmaFenceStrict)) => dma_fence = true,
                    Some(FULL_PROTECTIONS) => protections = true,
                    Some(Record::Processors(BootProcessors { online: 1 })) => processor = true,
                    Some(Record::Verdict(value)) => {
                        ensure!(verdict.replace(value).is_none(), "duplicate VMX verdict");
                    }
                    _ => {}
                }
            }
            Event::Exited(status) => {
                let result = verdict.context("VMX witness exited without a verdict")?;
                ensure!(
                    result.expected == 1 && result.is_clean_pass(),
                    "VMX witness failed"
                );
                ensure!(
                    expected_exit,
                    "VMX witness did not confirm both guest modes"
                );
                ensure!(
                    dma_fence && protections && processor,
                    "VMX boot evidence incomplete"
                );
                ensure!(
                    status.code() == Some(SELFTEST_PASSED),
                    "VMX verdict contradicted QEMU exit {status}"
                );
                println!("[xtask] nested VMX smoke passed");
                return Ok(());
            }
            Event::TimedOut => {
                machine.report_hang();
                bail!(
                    "nested VMX witness did not finish within {} seconds",
                    DEADLINE.as_secs()
                );
            }
        }
    }
}

fn require_kvm() -> Result<()> {
    if !cfg!(target_os = "linux") {
        bail!(
            "vmx-smoke requires Linux with nested Intel VMX; on Workstation use `cargo xtask vmware --vmx-smoke`"
        );
    }
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .context("nested VMX requires read/write access to /dev/kvm on the host")?;
    Ok(())
}
