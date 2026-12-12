use core::time::Duration;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use boot_record::{Fact, Record};
use native_abi::witness::{LOADER_AGREED, block_bench, nvme};

use super::{BlockFixture, Control, Event, Installation, Machine, Processors, Remapping, serial};
use crate::paths::RunDirectory;

const REQUESTS: u64 = (nvme::BATCH * nvme::LANES * nvme::ROUNDS) as u64;
const REQUIRED: &[Record] = &[
    Record::Fact(Fact::DmaFenceStrict),
    Record::Fact(Fact::IommuTranslating),
    Record::Fact(Fact::NvmeUp),
    Record::Processors(boot_record::Processors { online: 4 }),
];
const KERNEL_SAMPLE: &str = "[info ] nvme-bench: kernel queues=4 batch=32 requests=";

pub(crate) fn bench(run: &RunDirectory) -> Result<()> {
    let mut installation = Installation::locate()?;
    let mut medians = [0.0; 2];
    for (block_bytes, median) in [512, 4096].into_iter().zip(&mut medians) {
        installation.native_4k = block_bytes == 4096;
        let mut ratios = [0.0; 3];
        for (index, ratio) in ratios.iter_mut().enumerate() {
            let (kernel, fenced) = sample(run, &installation, block_bytes)
                .with_context(|| format!("NVMe {block_bytes}-byte sample {}", index + 1))?;
            *ratio = kernel as f64 / fenced as f64;
            println!(
                "[xtask] NVMe {block_bytes}-byte batch 32: kernel {:.0} reads/s, fenced {:.0} reads/s ({:.2}% of kernel)",
                REQUESTS as f64 * 1e9 / kernel as f64,
                REQUESTS as f64 * 1e9 / fenced as f64,
                *ratio * 100.0,
            );
        }
        ratios.sort_by(f64::total_cmp);
        *median = ratios[1];
        println!(
            "[xtask] NVMe {block_bytes}-byte median fenced throughput: {:.2}% of kernel",
            *median * 100.0,
        );
    }
    let [sectors, pages] = medians;
    ensure!(
        medians.iter().all(|ratio| (0.9..=1.1).contains(ratio)),
        "NVMe median fenced throughput was outside 90% to 110% of the kernel baseline (512-byte {:.2}%, 4096-byte {:.2}%)",
        sectors * 100.0,
        pages * 100.0,
    );
    Ok(())
}

fn sample(run: &RunDirectory, installation: &Installation, block_bytes: u32) -> Result<(u64, u64)> {
    let command = installation.command(
        run,
        Remapping::Present,
        Processors::Four,
        BlockFixture::NvmeBench,
    )?;
    let mut machine = Machine::launch(command, Control::None)?;
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut evidence = serial::Records::new(REQUIRED);
    let mut kernel = None;
    let mut fenced = None;
    let mut geometry_verified = false;
    let mut driver_exited = false;
    loop {
        match machine.next(deadline)? {
            Event::Line(line) => {
                serial::require_no_panic(&line, "NVMe benchmark")?;
                if let Some(reason) = line.strip_prefix("[warn ] nvme-bench: ") {
                    bail!("NVMe benchmark failed: {reason}");
                }
                if let Some(bytes) = line.strip_prefix("[info ] nvme-bench: native bytes=") {
                    let bytes = bytes
                        .parse::<u32>()
                        .context("reading native NVMe block size")?;
                    ensure!(
                        bytes == block_bytes,
                        "guest measured {bytes}-byte NVMe blocks"
                    );
                    ensure!(!geometry_verified, "duplicate NVMe geometry record");
                    geometry_verified = true;
                }
                if let Some(fields) = line.strip_prefix(KERNEL_SAMPLE) {
                    let (requests, elapsed) = fields
                        .split_once(" elapsed_ns=")
                        .context("malformed kernel NVMe sample")?;
                    let requests = requests.parse::<u64>().context("reading NVMe requests")?;
                    let elapsed = elapsed.parse::<u64>().context("reading kernel NVMe time")?;
                    ensure!(
                        requests == REQUESTS && elapsed > 0,
                        "invalid kernel NVMe sample"
                    );
                    ensure!(
                        kernel.replace(elapsed).is_none(),
                        "duplicate kernel NVMe sample"
                    );
                }
                match serial::read_record(&line)? {
                    Some(Record::Exit(exit)) if exit.status == nvme::DRIVER_AGREED => {
                        ensure!(!driver_exited, "duplicate NVMe driver verdict");
                        driver_exited = true;
                    }
                    Some(Record::Exit(exit)) if exit.status == LOADER_AGREED => {
                        evidence.require_all("NVMe benchmark")?;
                        ensure!(geometry_verified, "missing native NVMe block size");
                        ensure!(driver_exited, "missing replacement NVMe driver verdict");
                        return Ok((
                            kernel.context("missing kernel NVMe sample")?,
                            fenced.context("missing fenced NVMe sample")?,
                        ));
                    }
                    Some(Record::Exit(exit)) => {
                        let elapsed = block_bench::decode(exit.status).with_context(|| {
                            format!("NVMe witness exited with {:#x}", exit.status)
                        })?;
                        ensure!(
                            fenced.replace(elapsed).is_none(),
                            "duplicate fenced NVMe sample"
                        );
                    }
                    Some(record) => evidence.observe(record),
                    None => {}
                }
            }
            Event::Exited(status) => bail!("QEMU exited before the NVMe comparison ({status})"),
            Event::TimedOut => bail!("timed out waiting for the NVMe comparison"),
        }
    }
}
