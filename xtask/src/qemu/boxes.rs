use core::time::Duration;
use std::fs::{self, File};
use std::io::Read;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use boot_record::{Exit, Fact, Record, WorldClone};
use box_order::{Key, Order, Verb};
use native_abi::witness;
use native_abi::witness::boxes::{Header, KEY_BYTES, Reason, Report, SECTOR_BYTES, step};

use super::{BlockFixture, Control, Event, Installation, Machine, Processors, Remapping};
use super::{require_kvm, serial};
use crate::cargo::Profile;
use crate::image::{self, Kernel};
use crate::linux_image;
use crate::microvm;
use crate::paths::{BOXES_BINARY, Paths, RunDirectory};

pub(super) const MEDIA_NAME: &str = "boxes.img";
const MEMORY_MIB: u32 = 2048;
const DEADLINE: Duration = Duration::from_secs(300);
const CLONES: u16 = 16;
// Clones that run at once. Each holds a whole box's reservation, so all sixteen would not fit.
const WAVE: u16 = 8;
const ORIGINAL: u16 = 1;
// The clone killed at work, and more runs than it can finish while another box is copied.
const KILLED: u16 = ORIGINAL + CLONES + 1;
const KILLED_RUNS: usize = 100;
const PEER: &str = "10.0.2.2";
const DISK_SAMPLE: usize = 1 << 20;

const REQUIRED: &[Record] = &[
    Record::Fact(Fact::DmaFenceStrict),
    Record::Fact(Fact::IommuTranslating),
    serial::FULL_PROTECTIONS,
    Record::Processors(boot_record::Processors {
        online: Processors::Four.count(),
    }),
    Record::Exit(Exit {
        status: witness::SUPERVISOR_AGREED,
    }),
];

struct Script {
    key: Key,
    sequence: u64,
    steps: Vec<[u8; SECTOR_BYTES]>,
    // What the manager must report, in any order. Identities are judged on their own.
    expected: Vec<Report>,
    identities: usize,
    clones: usize,
}

impl Script {
    fn new(key: [u8; KEY_BYTES], root: &[u8]) -> Result<Self> {
        let mut script = Self {
            key: Key::new(key),
            sequence: 0,
            steps: Vec::new(),
            expected: Vec::new(),
            identities: 0,
            clones: 0,
        };
        script.write(root)?;
        Ok(script)
    }

    fn write(&mut self, root: &[u8]) -> Result<()> {
        let subject = ORIGINAL;
        let group = ORIGINAL.into();
        let text = format!("disk\n{}run\nid\n", network(subject));
        self.order(Verb::Start, subject, group, &text)?;
        self.identities += 1;
        self.expected.extend([
            Report::Ready { subject },
            Report::Frozen { identities: 0 },
            Report::Network { subject },
            Report::Ran { subject },
        ]);
        let sample = root.get(..DISK_SAMPLE).context("root.img is too small")?;
        let digest = crate::sha256::digest(sample);
        for (index, word) in (0..).zip(digest.as_chunks::<4>().0) {
            let word = u32::from_be_bytes(*word);
            self.expected.push(Report::Disk { index, word });
        }

        let replayed = *self.steps.last().context("no order to replay")?;
        self.refused(replayed, Reason::Replayed);
        let forged = self.sign(
            &Key::new([0; KEY_BYTES]),
            Verb::Clone { from: None },
            99,
            99,
            "",
        )?;
        self.refused(forged, Reason::Unproven);
        let from = Some(ORIGINAL);
        let foreign = self.sign(&self.key.clone(), Verb::Clone { from }, 99, 99, "")?;
        self.refused(foreign, Reason::ForeignGroup);

        let first = ORIGINAL + 1;
        for wave in (first..first + CLONES).step_by(WAVE.into()) {
            for subject in wave..wave + WAVE {
                self.clone_box(subject, None, subject.into())?;
            }
            for subject in wave..wave + WAVE {
                self.stop(subject, subject.into(), 0)?;
            }
        }
        let killed = Verb::Clone { from: None };
        self.order(killed, KILLED, KILLED.into(), &"run\n".repeat(KILLED_RUNS))?;
        self.clones += 1;
        // A copy of the box that has been running, for its own group.
        let subject = KILLED + 1;
        self.clone_box(subject, from, group)?;
        self.stop(subject, group, 0)?;
        self.order(Verb::Kill, KILLED, KILLED.into(), "")?;
        self.expected.push(Report::Killed { subject: KILLED });
        self.stop(ORIGINAL, group, 1)
    }

    fn clone_box(&mut self, subject: u16, from: Option<u16>, group: u32) -> Result<()> {
        let mut text = format!("reseed\n{}", network(subject));
        // The original drew its identity before it was copied, so only the image's copies draw one.
        if from.is_none() {
            text.push_str("id\n");
            self.identities += 1;
        }
        self.order(Verb::Clone { from }, subject, group, &text)?;
        self.clones += 1;
        self.expected
            .extend([Report::Reseeded { subject }, Report::Network { subject }]);
        Ok(())
    }

    fn stop(&mut self, subject: u16, group: u32, boots: u32) -> Result<()> {
        self.order(Verb::Stop, subject, group, "")?;
        self.expected.push(Report::Ended { subject, boots });
        Ok(())
    }

    fn order(&mut self, verb: Verb, subject: u16, group: u32, text: &str) -> Result<()> {
        let signed = self.sign(&self.key.clone(), verb, subject, group, text)?;
        self.steps.push(signed);
        Ok(())
    }

    fn sign(
        &mut self,
        key: &Key,
        verb: Verb,
        subject: u16,
        group: u32,
        text: &str,
    ) -> Result<[u8; SECTOR_BYTES]> {
        self.sequence += 1;
        let order = Order {
            verb,
            subject,
            group,
            sequence: self.sequence,
        };
        step(&order.sign(key)?, text).context("the text does not fit a step")
    }

    fn refused(&mut self, sector: [u8; SECTOR_BYTES], reason: Reason) {
        let step = self.steps.len() as u32;
        self.steps.push(sector);
        self.expected.push(Report::Refused { reason, step });
    }
}

fn network(subject: u16) -> String {
    format!("net 10.0.2.{} {PEER}\n", 20 + subject)
}

pub(crate) fn check(paths: &Paths, microvm: bool) -> Result<()> {
    require_kvm()?;
    let mut installation = Installation::locate()?.on_kvm();
    installation.memory_mib = MEMORY_MIB;
    let images = artifacts(paths)?;
    if microvm {
        microvm::measure(paths, &images[1])?;
    }
    let run = RunDirectory::create(paths)?;
    image::build_with_program(
        paths,
        Profile::Release,
        Kernel::ShippedOnKvm,
        BOXES_BINARY,
        &run.image(),
        None,
    )?;
    let mut key = [0; KEY_BYTES];
    File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut key))
        .context("drawing the control system's key")?;
    let script = Script::new(key, &images[2])?;
    let media = media(key, &script.steps, &images)?;
    fs::write(run.path().join(MEDIA_NAME), media).context("writing the boot media")?;

    let command = installation.command_with_network(
        &run,
        Remapping::Present,
        Processors::Four,
        BlockFixture::Boxes,
        "user,id=wizardnet,ipv6=off",
    )?;
    let mut machine = Machine::launch(command, Control::Qmp)?;
    observe(&mut machine, &script).inspect_err(|_| {
        // The screen is where the manager shows what the guests printed.
        let screen = paths.target_dir().join("box-check.ppm");
        let dump = format!("screendump {}", screen.display());
        if machine.qmp().and_then(|qmp| qmp.human(&dump)).is_ok() {
            println!("[xtask] the machine's screen is in {}", screen.display());
        }
    })
}

fn artifacts(paths: &Paths) -> Result<[Vec<u8>; 3]> {
    let files = linux_image::ARTIFACTS.map(|name| paths.target_dir().join("linux").join(name));
    if files.iter().any(|file| !file.is_file()) {
        linux_image::build(paths)?;
    }
    let read = |file: &std::path::PathBuf| {
        fs::read(file).with_context(|| format!("reading {}", file.display()))
    };
    let [kernel, initramfs, root] = &files;
    Ok([read(kernel)?, read(initramfs)?, read(root)?])
}

fn media(
    key: [u8; KEY_BYTES],
    steps: &[[u8; SECTOR_BYTES]],
    images: &[Vec<u8>; 3],
) -> Result<Vec<u8>> {
    let [kernel, initramfs, root] = images
        .each_ref()
        .map(|image| u32::try_from(image.len()).context("an image is too large"));
    let header = Header {
        key,
        wall_seconds: SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs(),
        steps: steps.len() as u32,
        kernel: kernel?,
        initramfs: initramfs?,
        root: root?,
    };
    let [first, second, third, end] = header.bounds();
    let mut media = header.encode().to_vec();
    media.extend_from_slice(steps.as_flattened());
    for (start, image) in [first, second, third].into_iter().zip(images) {
        media.resize(usize::try_from(start)?, 0);
        media.extend_from_slice(image);
    }
    media.resize(usize::try_from(end)?, 0);
    Ok(media)
}

fn observe(machine: &mut Machine, script: &Script) -> Result<()> {
    let deadline = Instant::now() + DEADLINE;
    let mut records = serial::Records::new(REQUIRED);
    let mut reports = Vec::new();
    let mut identities = Vec::new();
    let mut clones = Vec::new();
    loop {
        let line = match machine.next(deadline)? {
            Event::Line(line) => line,
            Event::Exited(status) => bail!("QEMU exited while the boxes ran ({status})"),
            Event::TimedOut => {
                machine.report_hang();
                bail!(
                    "the boxes did not finish within {} seconds",
                    DEADLINE.as_secs()
                );
            }
        };
        serial::require_no_panic(&line, "box")?;
        ensure!(!line.contains("iommu: fault"), "{line}");
        let Some(record) = serial::read_record(&line)? else {
            continue;
        };
        records.observe(record);
        match record {
            Record::WorldClone(clone) => clones.push(clone),
            Record::Exit(exit) if exit.status == witness::LOADER_AGREED => break,
            Record::Exit(exit) => match Report::decode(exit.status) {
                Some(report @ (Report::Failed { .. } | Report::Crashed { .. })) => {
                    bail!("the manager reported {report:?}");
                }
                Some(Report::Identity { subject, prefix }) => identities.push((subject, prefix)),
                Some(report) => reports.push(report),
                None => {}
            },
            _ => {}
        }
    }
    records.require_all("box")?;
    judge(script, reports, &identities, &clones)
}

fn judge(
    script: &Script,
    mut reports: Vec<Report>,
    identities: &[(u16, u32)],
    clones: &[WorldClone],
) -> Result<()> {
    for expected in &script.expected {
        let found = reports.iter().position(|report| report == expected);
        let found = found.with_context(|| format!("the manager never reported {expected:?}"))?;
        reports.swap_remove(found);
    }
    let sent = reports.len();
    reports.retain(|report| *report != Report::Ran { subject: KILLED });
    ensure!(
        sent - reports.len() < KILLED_RUNS,
        "box {KILLED} had finished its work when it was killed"
    );
    ensure!(reports.is_empty(), "unexpected reports: {reports:?}");
    ensure!(
        identities.len() == script.identities,
        "{} boxes drew an identity, not {}",
        identities.len(),
        script.identities
    );
    for (index, (subject, prefix)) in identities.iter().enumerate() {
        ensure!(
            identities[..index]
                .iter()
                .all(|(other, drawn)| other != subject && drawn != prefix),
            "box {subject} shares its identity {prefix:08x}"
        );
    }
    ensure!(
        clones.len() == script.clones,
        "the kernel recorded {} clones, not {}",
        clones.len(),
        script.clones
    );
    let (image, others) = clones.split_at(CLONES.into());
    println!(
        "[xtask] box clones from the frozen image (ns) {:?}, then of one to kill and the running box (ns) {:?}",
        image.iter().map(|clone| clone.elapsed).collect::<Vec<_>>(),
        others.iter().map(|clone| clone.elapsed).collect::<Vec<_>>(),
    );
    println!("[xtask] one Linux box booted, {CLONES} clones of it ran");
    Ok(())
}
