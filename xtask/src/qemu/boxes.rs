use core::net::Ipv4Addr;
use core::time::Duration;
use std::fs;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use boot_record::{Exit, Fact, Record, WorldClone};
use box_order::Key;
use box_order::wire::{Order, Verb};
use native_abi::witness;
use native_abi::witness::boxes::{Header, KEY_BYTES, Reason, Report, SECTOR_BYTES, step};

use super::{BlockFixture, Control, Event, Installation, Machine, Nic, Processors, Remapping};
use super::{require_kvm, serial, storage};
use crate::cargo::Profile;
use crate::cli::Devices;
use crate::image::{self, Kernel};
use crate::linux_image;
use crate::microvm;
use crate::paths::{BOXES_BINARY, NVME_IMAGE_NAME, Paths, RunDirectory};

pub(super) const MEDIA_NAME: &str = "boxes.img";
pub(crate) const MEMORY_MIB: u32 = 2048;
const SPARE_NAME: &str = "spare.img";
const SPARE_BYTES: u64 = 16 << 20;
const DEADLINE: Duration = Duration::from_secs(420);
const CLONES: u16 = 16;
// Clones that run at once. Each holds a whole box's reservation, so all sixteen would not fit.
const WAVE: u16 = 8;
const ORIGINAL: u16 = 1;
// The clone killed at work, and more runs than it can finish while another box is copied.
const KILLED: u16 = ORIGINAL + CLONES + 1;
const KILLED_RUNS: usize = 100;
// The two boxes that own the spare controller, one after the other.
const DRIVERS: [u16; 2] = [KILLED + 2, KILLED + 3];
const PEER: Ipv4Addr = Ipv4Addr::new(10, 0, 2, 2);
// Every box takes this host number plus its own, clear of what a hypervisor's network hands out.
const FIRST_HOST: u8 = 20;
const LAST_HOST: u8 = FIRST_HOST + KILLED as u8 + 1;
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

// Whether the machine has a second controller for a box to own.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Spare {
    Present,
    Absent,
}

struct Script {
    key: Key,
    peer: Ipv4Addr,
    spare: Spare,
    sequence: u64,
    steps: Vec<[u8; SECTOR_BYTES]>,
    // What the manager must report, in any order. Identities are judged on their own.
    expected: Vec<Report>,
    identities: usize,
    clones: usize,
}

impl Script {
    fn new(key: [u8; KEY_BYTES], root: &[u8], peer: Ipv4Addr, spare: Spare) -> Result<Self> {
        ensure!(
            !(FIRST_HOST..=LAST_HOST).contains(&peer.octets()[3]),
            "the boxes would take the address of their peer {peer}"
        );
        let mut script = Self {
            key: Key::new(key),
            peer,
            spare,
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
        let text = format!("disk\n{}run\nid\n", self.network(subject));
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
        self.stop(ORIGINAL, group, 1)?;
        if self.spare == Spare::Present {
            self.drive()?;
        }
        Ok(())
    }

    // The refused copy also makes the manager wait until the first box has answered.
    fn drive(&mut self) -> Result<()> {
        let [first, second] = DRIVERS;
        self.order(Verb::Drive, first, first.into(), "drive write\n")?;
        let from = Some(first);
        let key = self.key.clone();
        let copy = self.sign(&key, Verb::Clone { from }, 99, first.into(), "")?;
        self.refused(copy, Reason::Unfit);
        let taken = self.sign(&key, Verb::Drive, second, second.into(), "")?;
        self.refused(taken, Reason::Unfit);
        self.order(Verb::Kill, first, first.into(), "")?;
        self.order(Verb::Drive, second, second.into(), "drive read\n")?;
        self.expected.extend([
            Report::Ready { subject: first },
            Report::Killed { subject: first },
            Report::Ready { subject: second },
        ]);
        self.stop(second, second.into(), 1)
    }

    fn clone_box(&mut self, subject: u16, from: Option<u16>, group: u32) -> Result<()> {
        let mut text = format!("reseed\n{}", self.network(subject));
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

    fn network(&self, subject: u16) -> String {
        let [a, b, c, _] = self.peer.octets();
        let host = u16::from(FIRST_HOST) + subject;
        format!("net {a}.{b}.{c}.{host} {}\n", self.peer)
    }
}

pub(crate) fn check(paths: &Paths, microvm: bool, devices: Devices) -> Result<()> {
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
    let (script, media) = provision(&images, PEER, Spare::Present)?;
    let (block, nic) = match devices {
        Devices::Virtio => {
            fs::write(run.path().join(MEDIA_NAME), media).context("writing the boot media")?;
            (BlockFixture::Boxes, Nic::Virtio)
        }
        Devices::Vmware => {
            storage::write_media_namespace(&run.path().join(NVME_IMAGE_NAME), &media)?;
            (BlockFixture::Absent, Nic::E1000e)
        }
    };

    fs::File::create(run.path().join(SPARE_NAME))
        .and_then(|file| file.set_len(SPARE_BYTES))
        .context("making the spare controller's disk")?;

    let mut command = installation.command_with_nic(
        &run,
        Remapping::Present,
        Processors::Four,
        block,
        "user,id=wizardnet,ipv6=off",
        nic,
    )?;
    // After the kernel's own controller, which it takes as the first one that works.
    command.args([
        "-drive",
        &format!("if=none,id=spare,format=raw,file={SPARE_NAME}"),
        "-device",
        "nvme,serial=spare,drive=spare",
    ]);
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

pub(crate) fn boot_media(paths: &Paths, peer: Ipv4Addr) -> Result<Vec<u8>> {
    let (_, media) = provision(&artifacts(paths)?, peer, Spare::Absent)?;
    Ok(media)
}

// Judges a finished run by the orders in the media it ran from.
pub(crate) fn judge_records(media: &[u8], peer: Ipv4Addr, records: &[Record]) -> Result<()> {
    let header = media
        .first_chunk()
        .and_then(Header::decode)
        .context("the boot media has no header")?;
    let [_, _, root, _] = header.bounds();
    let part = |start: u64, end: u64| {
        media
            .get(usize::try_from(start)?..usize::try_from(end)?)
            .context("the boot media is cut short")
    };
    let steps = part(SECTOR_BYTES as u64, header.control_bytes())?;
    let root = part(root, root + u64::from(header.root))?;
    let script = Script::new(header.key, root, peer, Spare::Absent)?;
    ensure!(
        steps == script.steps.as_flattened(),
        "the boot media holds other orders than this revision writes"
    );
    let mut seen = Seen::default();
    for record in records {
        seen.observe(*record)?;
    }
    judge(&script, seen)
}

fn provision(images: &[Vec<u8>; 3], peer: Ipv4Addr, spare: Spare) -> Result<(Script, Vec<u8>)> {
    let mut key = [0; KEY_BYTES];
    getrandom::fill(&mut key).context("drawing the control system's key")?;
    let script = Script::new(key, &images[2], peer, spare)?;
    let media = media(key, &script.steps, images)?;
    Ok((script, media))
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

#[derive(Default)]
struct Seen {
    reports: Vec<Report>,
    identities: Vec<(u16, u32)>,
    clones: Vec<WorldClone>,
}

impl Seen {
    fn observe(&mut self, record: Record) -> Result<()> {
        match record {
            Record::WorldClone(clone) => self.clones.push(clone),
            Record::Exit(exit) => match Report::decode(exit.status) {
                Some(report @ (Report::Failed { .. } | Report::Crashed { .. })) => {
                    bail!("the manager reported {report:?}");
                }
                Some(Report::Identity { subject, prefix }) => {
                    self.identities.push((subject, prefix));
                }
                Some(report) => self.reports.push(report),
                None => {}
            },
            _ => {}
        }
        Ok(())
    }
}

fn observe(machine: &mut Machine, script: &Script) -> Result<()> {
    let deadline = Instant::now() + DEADLINE;
    let mut records = serial::Records::new(REQUIRED);
    let mut seen = Seen::default();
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
        if matches!(record, Record::Exit(exit) if exit.status == witness::LOADER_AGREED) {
            break;
        }
        seen.observe(record)?;
    }
    records.require_all("box")?;
    judge(script, seen)
}

fn judge(script: &Script, seen: Seen) -> Result<()> {
    let Seen {
        mut reports,
        identities,
        clones,
    } = seen;
    for expected in &script.expected {
        let found = reports.iter().position(|report| report == expected);
        let found = found.with_context(|| format!("the manager never reported {expected:?}"))?;
        reports.swap_remove(found);
    }
    let mut drives = Vec::new();
    reports.retain(|report| match report {
        Report::Drive { subject, prefix } => {
            drives.push((*subject, *prefix));
            false
        }
        _ => true,
    });
    let [first, second] = DRIVERS;
    ensure!(
        script.spare == Spare::Absent && drives.is_empty()
            || matches!(drives[..], [(one, wrote), (two, read)]
            if (one, two) == (first, second) && wrote == read),
        "box {second} did not read what box {first} left on their device: {drives:08x?}"
    );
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
    for clone in clones {
        println!(
            "[xtask] box clone in {} ns, {} ns of them on a processor",
            clone.elapsed, clone.ran
        );
    }
    println!("[xtask] one Linux box booted, {CLONES} clones of it ran");
    if script.spare == Spare::Present {
        println!(
            "[xtask] two Linux boxes drove one controller, the second after the first was killed"
        );
    }
    Ok(())
}
