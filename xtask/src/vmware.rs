use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};
use boot_record::{Exit, Fact, Processors, Protections, Ran, Record};
use native_abi::witness;
use panic_record::OPEN_PREFIX;

use crate::cargo::Profile;
use crate::image::{self, Kernel};
use crate::paths::{self, Paths, RunDirectory};
use crate::qemu::storage::{NAMESPACE_BYTES, write_namespace};
use crate::qemu::{VMX_SMOKE_PASSED, read_record};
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

pub(crate) fn generate(paths: &Paths, kernel: Kernel) -> Result<()> {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("the host clock predates the Unix epoch")?;
    let generation = (elapsed.as_nanos() << 32) | u128::from(std::process::id());
    let directory = vm_directory(paths, kernel);
    if directory.exists() {
        std::fs::remove_dir_all(&directory)
            .with_context(|| format!("resetting {}", directory.display()))?;
    }
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("creating {}", directory.display()))?;

    let flat = directory.join(FLAT_NAME);
    image::build(paths, Profile::Release, kernel, &flat, Some(generation))?;
    let (bytes, digest) = digest(&flat)?;
    write_descriptor(&directory.join(VMDK_NAME), FLAT_NAME, bytes)?;
    write_namespace(&directory.join(NVME_FLAT_NAME))?;
    write_descriptor(
        &directory.join(NVME_VMDK_NAME),
        NVME_FLAT_NAME,
        NAMESPACE_BYTES,
    )?;
    write(
        &directory.join(crate::platform_acpi::DMA_HANDOFF_FILE),
        &crate::platform_acpi::dma_handoff_table(),
    )?;

    let serial = format!("{SERIAL_PREFIX}{generation:032x}{SERIAL_SUFFIX}");
    let display_name = match kernel {
        Kernel::SelfTest => DISPLAY_NAME.to_string(),
        other => format!("{DISPLAY_NAME} ({})", other.label()),
    };
    let processors = if kernel == Kernel::VmxSmoke {
        1
    } else {
        PROCESSORS
    };
    let mut vmx = render(
        VMX_TEMPLATE,
        &[
            ("DISPLAY_NAME", display_name),
            ("PROCESSORS", processors.to_string()),
            ("VMDK_NAME", VMDK_NAME.to_string()),
            ("NVME_VMDK_NAME", NVME_VMDK_NAME.to_string()),
            (
                "DMA_HANDOFF_FILE",
                crate::platform_acpi::DMA_HANDOFF_FILE.to_string(),
            ),
            ("SERIAL_LOG", serial.clone()),
        ],
    )?;
    if kernel == Kernel::VmxSmoke {
        vmx.push_str("vhv.enable = \"TRUE\"\n");
    }
    let vmx_path = directory.join(VMX_NAME);
    write(&vmx_path, vmx.as_bytes())?;
    let serial_log = directory.join(&serial);
    write(&serial_log, &[])?;

    println!("[xtask] VMware VM ready: {}", vmx_path.display());
    println!(
        "[xtask] VMware {} image: {bytes} bytes, sha256 {}",
        kernel.label(),
        sha256::hex(&digest)
    );
    println!("[xtask] open it in VMware Workstation");
    println!(
        "[xtask] serial output will appear in {}",
        serial_log.display()
    );
    print_checklist(kernel);
    Ok(())
}

pub(crate) fn qualify(paths: &Paths, kernel: Kernel) -> Result<()> {
    let directory = vm_directory(paths, kernel);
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
    image::build(
        paths,
        Profile::Release,
        kernel,
        &run.image(),
        Some(generation),
    )?;
    ensure!(
        digest(&directory.join(FLAT_NAME))? == digest(&run.image())?,
        "the VMware boot image differs from a fresh build"
    );
    match kernel {
        Kernel::SelfTest => {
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
        Kernel::Shipped => {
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
        Kernel::VmxSmoke => {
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
                    Record::Protections(Protections {
                        write_protect: true,
                        smep: true,
                        smap: true,
                        umip: true,
                        nx: true,
                    }),
                ],
            )?;
            println!(
                "[xtask] VMware {} transcript {} verifies",
                kernel.label(),
                transcript.display()
            );
            return Ok(());
        }
        Kernel::IpcBench(_)
        | Kernel::BlockBench
        | Kernel::E1000eWitness
        | Kernel::E1000eTimings
        | Kernel::NetBench
        | Kernel::NvmeBench
        | Kernel::ShippedOnKvm
        | Kernel::NetworkWitness => {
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
        kernel.label(),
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

fn print_checklist(kernel: Kernel) {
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
        | Kernel::NetworkWitness => {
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

fn vm_directory(paths: &Paths, kernel: Kernel) -> PathBuf {
    paths.vm_dir().join(kernel.label())
}

fn digest(path: &Path) -> Result<(u64, [u8; 32])> {
    File::open(path)
        .and_then(sha256::digest_reader)
        .with_context(|| format!("hashing {}", path.display()))
}

fn write(path: &Path, contents: &[u8]) -> Result<()> {
    std::fs::write(path, contents).with_context(|| format!("writing {}", path.display()))
}
