use core::time::Duration;
use std::fs;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use boot_record::{Exit, Fact, Record, WorldClone};
use image_store::{Error, ReadOnly};
use native_abi::witness;
use nvme::{StoreStep, WORLD_STORE_OWNER};

use super::{EDGE, SIZE, Snapshot, damage_active_index, launch, require_guards, scratch};
use crate::paths::{NVME_IMAGE_NAME, RunDirectory};
use crate::qemu::{Event, Installation, Processors, require_kvm, serial};

const REQUIRED: &[Record] = &[
    Record::Fact(Fact::DmaFenceStrict),
    Record::Fact(Fact::IommuTranslating),
    Record::Fact(Fact::NvmeUp),
    serial::FULL_PROTECTIONS,
    Record::Processors(boot_record::Processors {
        online: Processors::Four.count(),
    }),
    Record::Fact(Fact::WorldRestored),
    Record::Fact(Fact::Settled),
    Record::Exit(Exit {
        status: witness::AGREED,
    }),
    Record::Exit(Exit {
        status: witness::SUPERVISOR_NO_DIRECTORY,
    }),
    Record::Exit(Exit {
        status: witness::LOADER_AGREED,
    }),
];

const COPIES: usize = 16;
// Whatever else the host runs only adds time, so each time is judged by its best of these boots.
const BOOTS: usize = 5;

struct Sample {
    clones: [WorldClone; COPIES],
    resume: u64,
}

impl Sample {
    fn qualifies(&self) -> bool {
        self.clones
            .iter()
            .all(|clone| (1..1_000_000).contains(&clone.ran))
            && (1..10_000_000).contains(&self.resume)
    }

    fn keep_best(&mut self, other: &Self) {
        for (best, clone) in self.clones.iter_mut().zip(&other.clones) {
            if clone.ran < best.ran {
                *best = *clone;
            }
        }
        self.resume = self.resume.min(other.resume);
    }
}

pub(crate) fn qualify(run: &RunDirectory) -> Result<()> {
    require_kvm()?;
    let mut machine = Worlds::new(run, Installation::locate()?.on_kvm());
    for bytes in BLOCKS {
        let mut best = machine.measure(bytes)?;
        for _ in 1..BOOTS {
            if best.qualifies() {
                break;
            }
            best.keep_best(&machine.measure(bytes)?);
        }
        ensure!(
            best.qualifies(),
            "each world clone must use under 1 ms of its processor and each NVMe resume under 10 ms, \
             in the best of {BOOTS} boots; the slowest clone used {} ns and the resume took {} ns",
            best.clones.iter().map(|clone| clone.ran).max().unwrap_or(0),
            best.resume
        );
    }
    Ok(())
}

pub(crate) fn probe(run: &RunDirectory) -> Result<()> {
    println!("[xtask] functional world probe only, no latency qualification");
    let mut machine = Worlds::new(run, Installation::locate()?);
    for bytes in BLOCKS {
        machine.measure(bytes)?;
    }
    Ok(())
}

const BLOCKS: [u32; 2] = [512, 4096];

struct Worlds<'run> {
    run: &'run RunDirectory,
    installation: Installation,
}

impl<'run> Worlds<'run> {
    const fn new(run: &'run RunDirectory, installation: Installation) -> Self {
        Self { run, installation }
    }

    fn measure(&mut self, bytes: u32) -> Result<Sample> {
        let path = self.run.path().join(NVME_IMAGE_NAME);
        self.installation.native_4k = bytes == 4096;
        let disk = scratch(bytes)?;
        fs::write(&path, &disk)?;
        let result = boot(self.run, &self.installation, bytes)
            .with_context(|| format!("worlds on {bytes}-byte NVMe"))?;
        let mut recovered = fs::read(&path)?;
        require_guards(&disk, &recovered)?;
        let partition = &mut recovered[EDGE..SIZE - EDGE];
        ReadOnly::open(&mut Snapshot(partition), WORLD_STORE_OWNER)?;
        ensure!(
            matches!(
                ReadOnly::open(&mut Snapshot(partition), [0x42; 32]),
                Err(Error::WrongOwner)
            ),
            "world store visible to the boot image owner"
        );
        damage_active_index(partition)?;
        ensure!(
            matches!(
                ReadOnly::open(&mut Snapshot(partition), WORLD_STORE_OWNER),
                Err(Error::Corrupt)
            ),
            "damaged world index was admitted"
        );
        println!(
            "[xtask] NVMe {bytes}-byte blocks, world clones (ns) {:?}, on a processor (ns) {:?}, resume (ns) {}",
            result.clones.map(|clone| clone.elapsed),
            result.clones.map(|clone| clone.ran),
            result.resume
        );
        Ok(result)
    }
}

fn boot(run: &RunDirectory, installation: &Installation, bytes: u32) -> Result<Sample> {
    let mut machine = launch(run, installation, StoreStep::Worlds)?;
    let deadline = Instant::now() + Duration::from_secs(180);
    let admission =
        format!("[info ] nvme-store: Worlds complete on {bytes}-byte blocks, exclusive");
    let mut records = serial::Records::new(REQUIRED);
    let mut mounted = false;
    let mut settled = false;
    let mut loader = false;
    let mut supervisor = false;
    let mut clones = [WorldClone { elapsed: 0, ran: 0 }; COPIES];
    let mut slots = clones.iter_mut();
    let mut resume = None;
    while !settled || !loader || !supervisor {
        let line = match machine.next(deadline)? {
            Event::Line(line) => line,
            Event::Exited(status) => bail!("QEMU exited during world restoration ({status})"),
            Event::TimedOut => bail!("world restoration timed out"),
        };
        serial::require_no_panic(&line, "world restoration")?;
        ensure!(
            !line.starts_with("[warn ] nvme-store:") && !line.contains("iommu: fault"),
            "{line}"
        );
        mounted |= line == admission;
        let Some(record) = serial::read_record(&line)? else {
            continue;
        };
        records.observe(record);
        match record {
            Record::Fact(Fact::Settled) => settled = true,
            Record::Exit(exit) if exit.status == witness::LOADER_AGREED => loader = true,
            Record::Exit(exit) if exit.status == witness::SUPERVISOR_NO_DIRECTORY => {
                supervisor = true;
            }
            Record::WorldClone(clone) => {
                ensure!(clone.elapsed != 0, "zero world clone duration");
                *slots.next().context("unexpected extra world clone")? = clone;
            }
            Record::WorldResume(ns) => {
                ensure!(
                    mounted && ns != 0 && resume.replace(ns).is_none(),
                    "invalid NVMe world resume sample"
                );
            }
            _ => {}
        }
    }
    records.require_all("world restoration")?;
    ensure!(
        slots.len() == 0,
        "missing {} world clone times",
        slots.len()
    );
    Ok(Sample {
        clones,
        resume: resume.context("missing NVMe world resume sample")?,
    })
}
