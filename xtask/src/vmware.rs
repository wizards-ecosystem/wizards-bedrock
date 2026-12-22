use core::net::Ipv4Addr;
use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use boot_record::{Exit, Fact, Processors, Ran, Record};
use native_abi::witness;
use panic_record::OPEN_PREFIX;

use crate::cargo::Profile;
use crate::image::{self, Kernel};
use crate::paths::{self, BOXES_BINARY, Paths, RunDirectory, WITNESS_PACKAGE};
use crate::qemu::storage::{
    MEDIA_NAMESPACE_BYTES, NAMESPACE_BYTES, read_media_namespace, write_media_namespace,
    write_namespace,
};
use crate::qemu::{VMX_SMOKE_PASSED, boxes, read_record, serial::FULL_PROTECTIONS};
use crate::sha256;

const VMDK_TEMPLATE: &str = include_str!("../templates/bedrock.vmdk.in");
const VMX_TEMPLATE: &str = include_str!("../templates/bedrock.vmx.in");
const FLAT_NAME: &str = "bedrock-flat.img";
const VMDK_NAME: &str = "bedrock.vmdk";
const NVME_VMDK_NAME: &str = "wizard-nvm.vmdk";
const NVME_FLAT_NAME: &str = "wizard-nvm-flat.img";
const VMX_NAME: &str = "bedrock.vmx";
const DISPLAY_NAME: &str = "The Wizard's Bedrock";
const SERIAL_PREFIX: &str = "serial-";
const SERIAL_SUFFIX: &str = ".log";
const PROCESSORS: usize = 4;
const HEADS: u64 = 255;
const SECTORS_PER_TRACK: u64 = 63;
const MEMORY_MIB: u32 = 512;
const PEER_NAME: &str = "network-peer.txt";
const NAT_CONFIGURATION: &str = if cfg!(windows) {
    r"C:\ProgramData\VMware\vmnetnat.conf"
} else {
    "/etc/vmware/vmnet8/nat/nat.conf"
};
const NESTED_VMX: &str = "vhv.enable = \"TRUE\"\n";
// Slot 224 is the first function of pciBridge6, beside the bridges that hold the NVMe controllers.
const NAT_ADAPTER: &str = "ethernet0.present = \"TRUE\"
ethernet0.virtualDev = \"e1000e\"
ethernet0.connectionType = \"nat\"
ethernet0.addressType = \"generated\"
ethernet0.pciSlotNumber = \"224\"
";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Machine {
    Kernel(Kernel),
    Boxes,
}

impl Machine {
    const fn kernel(self) -> Kernel {
        match self {
            Self::Kernel(kernel) => kernel,
            Self::Boxes => Kernel::Shipped,
        }
    }

    const fn program(self) -> &'static str {
        match self {
            Self::Kernel(_) => WITNESS_PACKAGE,
            Self::Boxes => BOXES_BINARY,
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Kernel(kernel) => kernel.label(),
            Self::Boxes => "boxes",
        }
    }
}

pub(crate) fn generate(paths: &Paths, machine: Machine) -> Result<()> {
    let boxes = match machine {
        Machine::Boxes => {
            let peer = nat_gateway()?;
            Some((peer, boxes::boot_media(paths, peer)?))
        }
        Machine::Kernel(_) => None,
    };
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("the host clock predates the Unix epoch")?;
    let generation = (elapsed.as_nanos() << 32) | u128::from(std::process::id());
    let directory = vm_directory(paths, machine);
    if directory.exists() {
        std::fs::remove_dir_all(&directory)
            .with_context(|| format!("resetting {}", directory.display()))?;
    }
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("creating {}", directory.display()))?;

    let flat = directory.join(FLAT_NAME);
    build_image(paths, machine, &flat, generation)?;
    let (bytes, digest) = digest(&flat)?;
    write_descriptor(&directory.join(VMDK_NAME), FLAT_NAME, bytes)?;
    let namespace = directory.join(NVME_FLAT_NAME);
    let namespace_bytes = match &boxes {
        Some((peer, media)) => {
            write(&directory.join(PEER_NAME), peer.to_string().as_bytes())?;
            write_media_namespace(&namespace, media)?;
            MEDIA_NAMESPACE_BYTES
        }
        None => {
            write_namespace(&namespace)?;
            NAMESPACE_BYTES
        }
    };
    write_descriptor(
        &directory.join(NVME_VMDK_NAME),
        NVME_FLAT_NAME,
        namespace_bytes,
    )?;
    write(
        &directory.join(crate::platform_acpi::DMA_HANDOFF_FILE),
        &crate::platform_acpi::dma_handoff_table(),
    )?;

    let serial = format!("{SERIAL_PREFIX}{generation:032x}{SERIAL_SUFFIX}");
    let display_name = match machine {
        Machine::Kernel(Kernel::SelfTest) => DISPLAY_NAME.to_string(),
        other => format!("{DISPLAY_NAME} ({})", other.label()),
    };
    let processors = if machine == Machine::Kernel(Kernel::VmxSmoke) {
        1
    } else {
        PROCESSORS
    };
    let (memory_mib, extra) = match machine {
        Machine::Boxes => (boxes::MEMORY_MIB, [NESTED_VMX, NAT_ADAPTER].as_slice()),
        Machine::Kernel(Kernel::VmxSmoke) => (MEMORY_MIB, [NESTED_VMX].as_slice()),
        Machine::Kernel(_) => (MEMORY_MIB, [].as_slice()),
    };
    let mut vmx = render(
        VMX_TEMPLATE,
        &[
            ("DISPLAY_NAME", display_name),
            ("PROCESSORS", processors.to_string()),
            ("MEMORY_MIB", memory_mib.to_string()),
            ("VMDK_NAME", VMDK_NAME.to_string()),
            ("NVME_VMDK_NAME", NVME_VMDK_NAME.to_string()),
            (
                "DMA_HANDOFF_FILE",
                crate::platform_acpi::DMA_HANDOFF_FILE.to_string(),
            ),
            ("SERIAL_LOG", serial.clone()),
        ],
    )?;
    vmx.extend(extra.iter().copied());
    let vmx_path = directory.join(VMX_NAME);
    write(&vmx_path, vmx.as_bytes())?;
    let serial_log = directory.join(&serial);
    write(&serial_log, &[])?;

    println!("[xtask] VMware VM ready: {}", vmx_path.display());
    println!(
        "[xtask] VMware {} image: {bytes} bytes, sha256 {}",
        machine.label(),
        sha256::hex(&digest)
    );
    println!("[xtask] open it in VMware Workstation");
    println!(
        "[xtask] serial output will appear in {}",
        serial_log.display()
    );
    print_checklist(machine);
    Ok(())
}

pub(crate) fn qualify(paths: &Paths, machine: Machine) -> Result<()> {
    let directory = vm_directory(paths, machine);
    let (transcript, generation) = transcript_path(&directory)?;
    let text = std::fs::read_to_string(&transcript)
        .with_context(|| format!("reading {}", transcript.display()))?
        .replace("\r\n", "\n");
    ensure!(
        !text.contains(OPEN_PREFIX),
        "the VMware transcript contains a kernel panic"
    );
    let records = text
        .lines()
        .filter_map(|line| read_record(line).transpose())
        .collect::<Result<Vec<_>>>()?;
    let mut generations = records.iter().filter_map(|record| match *record {
        Record::Qualification(generation) => Some(generation),
        _ => None,
    });
    ensure!(
        generations.next() == Some(generation) && generations.next().is_none(),
        "the VMware transcript must contain its generated image identity once"
    );
    let run = RunDirectory::create(paths)?;
    build_image(paths, machine, &run.image(), generation)?;
    ensure!(
        digest(&directory.join(FLAT_NAME))? == digest(&run.image())?,
        "the VMware boot image differs from a fresh build"
    );
    match machine {
        Machine::Boxes => {
            require_records(
                &records,
                &[
                    FULL_PROTECTIONS,
                    Record::Exit(Exit {
                        status: witness::SUPERVISOR_AGREED,
                    }),
                    Record::Exit(Exit {
                        status: witness::LOADER_AGREED,
                    }),
                ],
            )?;
            ensure!(
                !text.contains("iommu: fault"),
                "the VMware transcript records a DMA fault"
            );
            let peer = directory.join(PEER_NAME);
            let peer = std::fs::read_to_string(&peer)
                .with_context(|| format!("reading {}", peer.display()))?
                .parse()
                .with_context(|| format!("{} holds no address", peer.display()))?;
            let media = read_media_namespace(&directory.join(NVME_FLAT_NAME))?;
            boxes::judge_records(&media, peer, &records)?;
        }
        Machine::Kernel(Kernel::SelfTest) => {
            let verdicts = records
                .iter()
                .filter_map(|record| match *record {
                    Record::Verdict(verdict) => Some(verdict),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let [verdict] = verdicts.as_slice() else {
                bail!(
                    "the VMware transcript has {} self-test verdicts",
                    verdicts.len()
                );
            };
            ensure!(
                verdict.is_clean_pass(),
                "the VMware self-test verdict passed {} of {} checks with {} failures",
                verdict.passed,
                verdict.expected,
                verdict.failed
            );
        }
        Machine::Kernel(Kernel::Shipped) => {
            require_records(
                &records,
                &[
                    Record::Fact(Fact::Settled),
                    Record::Exit(Exit {
                        status: witness::AGREED,
                    }),
                    Record::Exit(Exit {
                        status: witness::SUPERVISOR_AGREED,
                    }),
                    Record::Exit(Exit {
                        status: witness::LOADER_AGREED,
                    }),
                ],
            )?;
        }
        Machine::Kernel(Kernel::VmxSmoke) => {
            let verdicts = records
                .iter()
                .filter_map(|record| match *record {
                    Record::Verdict(verdict) => Some(verdict),
                    _ => None,
                })
                .collect::<Vec<_>>();
            let [verdict] = verdicts.as_slice() else {
                bail!("the VMware transcript has {} VMX verdicts", verdicts.len());
            };
            ensure!(
                verdict.expected == 1 && verdict.is_clean_pass(),
                "the VMware VMX witness did not pass its exit check"
            );
            ensure!(
                text.lines()
                    .filter(|line| *line == VMX_SMOKE_PASSED)
                    .count()
                    == 1,
                "the VMware VMX witness must confirm both guest modes exactly once"
            );
            require_records(
                &records,
                &[
                    Record::Processors(Processors { online: 1 }),
                    Record::Ran(Ran { processors: 1 }),
                    Record::Fact(Fact::DmaFenceStrict),
                    Record::Fact(Fact::IommuTranslating),
                    FULL_PROTECTIONS,
                ],
            )?;
            println!(
                "[xtask] VMware {} transcript {} verifies",
                machine.label(),
                transcript.display()
            );
            return Ok(());
        }
        Machine::Kernel(
            Kernel::IpcBench(_)
            | Kernel::BlockBench
            | Kernel::E1000eWitness
            | Kernel::E1000eTimings
            | Kernel::NetBench
            | Kernel::NvmeBench
            | Kernel::ShippedOnKvm
            | Kernel::NetworkWitness
            | Kernel::CrashProbe,
        ) => {
            bail!("special-purpose images are outside VMware release qualification")
        }
    }
    require_records(
        &records,
        &[
            Record::Processors(Processors { online: PROCESSORS }),
            Record::Ran(Ran {
                processors: PROCESSORS,
            }),
            Record::Fact(Fact::IommuTranslating),
            Record::Fact(Fact::NvmeCandidateRetired),
            Record::Fact(Fact::NvmeUp),
            Record::Fact(Fact::Fat32Mounted),
        ],
    )?;
    println!(
        "[xtask] VMware {} transcript {} verifies",
        machine.label(),
        transcript.display()
    );
    Ok(())
}

fn require_records(records: &[Record], required: &[Record]) -> Result<()> {
    for record in required {
        ensure!(
            records.contains(record),
            "the VMware transcript never writes `{record}`"
        );
    }
    Ok(())
}

// Substituted text is never rescanned, and an unknown placeholder is an error.
fn render(template: &str, values: &[(&str, String)]) -> Result<String> {
    let mut rendered = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find("{{") {
        rendered.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        let end = after
            .find("}}")
            .context("unterminated placeholder in template")?;
        let key = &after[..end];
        let value = values
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value)
            .with_context(|| format!("template names an unknown placeholder: {key}"))?;
        rendered.push_str(value);
        rest = &after[end + 2..];
    }
    rendered.push_str(rest);
    Ok(rendered)
}

// Cylinders round up, since truncating would declare less than the extent it describes.
fn write_descriptor(path: &Path, flat_name: &str, bytes: u64) -> Result<()> {
    let sectors = bytes / paths::SECTOR_SIZE;
    let cylinders = sectors.div_ceil(HEADS * SECTORS_PER_TRACK);
    let vmdk = render(
        VMDK_TEMPLATE,
        &[
            ("SECTORS", sectors.to_string()),
            ("FLAT_NAME", flat_name.to_string()),
            ("CYLINDERS", cylinders.to_string()),
            ("HEADS", HEADS.to_string()),
            ("SECTORS_PER_TRACK", SECTORS_PER_TRACK.to_string()),
        ],
    )?;
    write(path, vmdk.as_bytes())
}

fn print_checklist(machine: Machine) {
    let kernel = match machine {
        Machine::Kernel(kernel) => kernel,
        Machine::Boxes => {
            println!("[xtask] this machine needs nested virtualization and VMware's NAT network;");
            println!("        it is done when the fresh serial log has the loader's exit record:");
            println!("        `status={}`", witness::LOADER_AGREED);
            return;
        }
    };
    match kernel {
        Kernel::SelfTest => {
            println!("[xtask] this is the self-test kernel; it needs no input:");
            println!(
                "        look for `record v{} verdict` in the fresh serial log",
                boot_record::VERSION
            );
        }
        Kernel::Shipped => {
            println!("[xtask] this is the shipped kernel, verify its fresh serial log:");
            println!("        1. storage reaches `nvme: up` and `fat32: mounted`");
            println!("        2. tmpfs and devfs complete their namespace survey");
            println!("        3. ring 3 launches and `kernel: reading the keyboard` settles");
            println!("        4. no `KERNEL PANIC` appears");
        }
        Kernel::IpcBench(_) => {
            println!("[xtask] look for `ipc-bench: online=` samples in the fresh serial log");
        }
        Kernel::NvmeBench
        | Kernel::ShippedOnKvm
        | Kernel::NetBench
        | Kernel::E1000eWitness
        | Kernel::E1000eTimings
        | Kernel::NetworkWitness
        | Kernel::CrashProbe => {
            println!("[xtask] this fixture requires the QEMU test harness");
        }
        Kernel::VmxSmoke => {
            println!(
                "[xtask] verify both VMX guest modes and the one-check verdict in the fresh serial log"
            );
        }
        Kernel::BlockBench => {
            println!("[xtask] look for `block-bench: kernel` in the fresh serial log");
        }
    }
}

fn transcript_path(directory: &Path) -> Result<(PathBuf, u128)> {
    let entries =
        std::fs::read_dir(directory).with_context(|| format!("listing {}", directory.display()))?;
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if let Some(id) = name
            .strip_prefix(SERIAL_PREFIX)
            .and_then(|name| name.strip_suffix(SERIAL_SUFFIX))
        {
            let generation = u128::from_str_radix(id, 16)
                .with_context(|| format!("invalid image identity in {name}"))?;
            found.push((entry.path(), generation));
        }
    }
    match found.as_slice() {
        [(transcript, generation)] => Ok((transcript.clone(), *generation)),
        _ => bail!(
            "{} holds {} generated serial logs, expected one",
            directory.display(),
            found.len()
        ),
    }
}

fn vm_directory(paths: &Paths, machine: Machine) -> PathBuf {
    paths.vm_dir().join(machine.label())
}

fn build_image(paths: &Paths, machine: Machine, at: &Path, generation: u128) -> Result<()> {
    image::build_with_program(
        paths,
        Profile::Release,
        machine.kernel(),
        machine.program(),
        at,
        Some(generation),
    )
}

fn nat_gateway() -> Result<Ipv4Addr> {
    let text = std::fs::read_to_string(NAT_CONFIGURATION).with_context(|| {
        format!("reading VMware's NAT gateway from {NAT_CONFIGURATION}; is Workstation installed?")
    })?;
    text.lines()
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| key.trim() == "ip")
        .and_then(|(_, network)| network.trim().strip_suffix("/24")?.parse().ok())
        .with_context(|| format!("{NAT_CONFIGURATION} has no `ip = A.B.C.D/24` line"))
}

fn digest(path: &Path) -> Result<(u64, [u8; 32])> {
    File::open(path)
        .and_then(sha256::digest_reader)
        .with_context(|| format!("hashing {}", path.display()))
}

fn write(path: &Path, contents: &[u8]) -> Result<()> {
    std::fs::write(path, contents).with_context(|| format!("writing {}", path.display()))
}
