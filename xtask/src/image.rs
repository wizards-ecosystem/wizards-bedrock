pub(crate) mod corpus;
mod esp;
mod mbr;
pub(crate) mod media;
mod witness;

use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use fatfs::{FatType, FileSystem, FsOptions, ReadWriteSeek};
use fscommon::{BufStream, StreamSlice};

use crate::cargo::{self, Profile};
use crate::paths::{self, Paths};

// Only a self-test kernel prints it, as one literal that the optimiser cannot split.
const SELFTEST_IMAGE_MARKER: &str = "selftest: image marker v1";
const IPC_BENCH_IMAGE_MARKER: &str = "ipc-bench: image marker v1";
const IPC_PER_CPU_IMAGE_MARKER: &str = "ipc-bench: per-cpu image marker v1";
const IPC_QUIESCENT_IMAGE_MARKER: &str = "ipc-bench: quiescent image marker v1";
const NETWORK_WITNESS_IMAGE_MARKER: &str = "network-witness: image marker v1";
const BLOCK_BENCH_IMAGE_MARKER: &str = "block-bench: image marker v1";
const CRASH_PROBE_IMAGE_MARKER: &str = "crash-probe: image marker v1";
const VMX_SMOKE_IMAGE_MARKER: &str = "vmx-smoke: image marker v1";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PinMode {
    #[default]
    Shared,
    PerCpu,
    Quiescent,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kernel {
    Shipped,
    SelfTest,
    IpcBench(PinMode),
    BlockBench,
    E1000eWitness,
    E1000eTimings,
    NetBench,
    NvmeBench,
    NetworkWitness,
    CrashProbe,
    VmxSmoke,
    ShippedOnKvm,
}

impl Kernel {
    fn features(self) -> &'static [&'static str] {
        match self {
            Self::Shipped => &[],
            Self::SelfTest => &[paths::SELFTEST_FEATURE],
            Self::IpcBench(PinMode::Shared) => &["ipc-counted-pins"],
            Self::IpcBench(PinMode::PerCpu) => &["ipc-bench"],
            Self::IpcBench(PinMode::Quiescent) => &["ipc-quiescent-pins"],
            Self::BlockBench => &["block-bench"],
            Self::E1000eWitness => &["e1000e-witness"],
            Self::E1000eTimings => &["e1000e-timings"],
            Self::NetBench => &["net-bench"],
            Self::NvmeBench => &["nvme-bench"],
            Self::NetworkWitness => &["network-witness"],
            Self::CrashProbe => &["crash-probe"],
            Self::VmxSmoke => &["vmx-smoke"],
            Self::ShippedOnKvm => &["qemu-kvm"],
        }
    }

    fn identify(bytes: &[u8]) -> Self {
        for (marker, kernel) in [
            (IPC_BENCH_IMAGE_MARKER, Self::IpcBench(PinMode::Shared)),
            (IPC_PER_CPU_IMAGE_MARKER, Self::IpcBench(PinMode::PerCpu)),
            (
                IPC_QUIESCENT_IMAGE_MARKER,
                Self::IpcBench(PinMode::Quiescent),
            ),
            (SELFTEST_IMAGE_MARKER, Self::SelfTest),
            (BLOCK_BENCH_IMAGE_MARKER, Self::BlockBench),
            ("e1000e-timings: image marker v1", Self::E1000eTimings),
            ("e1000e-witness: image marker v1", Self::E1000eWitness),
            ("net-bench: image marker v1", Self::NetBench),
            ("nvme-bench: image marker v1", Self::NvmeBench),
            (NETWORK_WITNESS_IMAGE_MARKER, Self::NetworkWitness),
            (CRASH_PROBE_IMAGE_MARKER, Self::CrashProbe),
            (VMX_SMOKE_IMAGE_MARKER, Self::VmxSmoke),
            ("qemu-kvm: image marker v1", Self::ShippedOnKvm),
        ] {
            let marker = marker.as_bytes();
            if bytes.windows(marker.len()).any(|window| window == marker) {
                return kernel;
            }
        }
        Self::Shipped
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Shipped => "shipped",
            Self::SelfTest => "self-test",
            Self::IpcBench(PinMode::Shared) => "ipc-bench",
            Self::IpcBench(PinMode::PerCpu) => "ipc-bench-per-cpu",
            Self::IpcBench(PinMode::Quiescent) => "ipc-bench-quiescent",
            Self::BlockBench => "block-bench",
            Self::E1000eWitness => "e1000e-witness",
            Self::E1000eTimings => "e1000e-timings",
            Self::NetBench => "net-bench",
            Self::NvmeBench => "nvme-bench",
            Self::NetworkWitness => "network-witness",
            Self::CrashProbe => "crash-probe",
            Self::VmxSmoke => "vmx-smoke",
            Self::ShippedOnKvm => "shipped on KVM",
        }
    }
}

pub(crate) fn build(
    paths: &Paths,
    profile: Profile,
    kernel: Kernel,
    destination: &Path,
    qualification: Option<u128>,
) -> Result<()> {
    build_with_program(
        paths,
        profile,
        kernel,
        paths::WITNESS_PACKAGE,
        destination,
        qualification,
    )
}

// `program` is the ring 3 binary the image's loader starts.
pub(crate) fn build_with_program(
    paths: &Paths,
    profile: Profile,
    kernel: Kernel,
    program: &str,
    destination: &Path,
    qualification: Option<u128>,
) -> Result<()> {
    let bytes = cargo::build_kernel(paths, profile, kernel.features())?;
    let payloads = witness::build(paths, program)?;
    println!("[xtask] creating disk image {}", destination.display());
    let partial = destination.with_extension("partial");
    let assembled = paths::create_read_write(&partial)
        .with_context(|| format!("creating {}", partial.display()))
        .and_then(|mut disk| {
            assemble(paths, kernel, &bytes, &payloads, &mut disk, qualification)?;
            disk.sync_all()
                .with_context(|| format!("syncing {}", partial.display()))
        });
    if let Err(error) = assembled {
        let _ = std::fs::remove_file(&partial);
        return Err(error);
    }
    std::fs::rename(&partial, destination)
        .with_context(|| format!("publishing {}", destination.display()))
}

fn assemble(
    paths: &Paths,
    wanted: Kernel,
    kernel: &[u8],
    payloads: &witness::Payloads,
    disk: &mut File,
    qualification: Option<u128>,
) -> Result<()> {
    let bytes = paths::DISK_MIB * 1024 * 1024;
    disk.set_len(bytes).context("sizing the disk image")?;
    let partition =
        mbr::PartitionEntry::efi_system(paths::PART_START_LBA, bytes / paths::SECTOR_SIZE)?;
    mbr::write(&mut *disk, &mbr::record(&[partition]))?;

    let mut volume = esp_volume(&mut *disk, partition)?;
    esp::format(&mut volume, FatType::Fat32)?;
    let filesystem =
        FileSystem::new(volume, FsOptions::new()).context("mounting the EFI system partition")?;
    esp::populate(&filesystem, paths, kernel, payloads, qualification)?;
    filesystem
        .unmount()
        .context("flushing the EFI system partition")?;

    let carried = read_boot_file(&mut *disk, partition, paths::KERNEL_ON_ESP)?;
    if carried != kernel {
        bail!("the kernel read back from the image differs from the verified artifact");
    }
    let found = Kernel::identify(&carried);
    if found != wanted {
        bail!(
            "requested a {} kernel image, but its payload identifies as {}",
            wanted.label(),
            found.label()
        );
    }
    println!("[xtask] image ready ({} kernel read back)", found.label());
    Ok(())
}

fn esp_volume<D: ReadWriteSeek>(
    disk: D,
    partition: mbr::PartitionEntry,
) -> Result<BufStream<StreamSlice<D>>> {
    let start = u64::from(partition.start_lba) * paths::SECTOR_SIZE;
    let end = start + u64::from(partition.sectors) * paths::SECTOR_SIZE;
    let slice = StreamSlice::new(disk, start, end)
        .context("addressing the EFI system partition within the image")?;
    Ok(BufStream::new(slice))
}

pub(crate) fn read_loader(image: &Path) -> Result<Vec<u8>> {
    let disk = File::open(image)?;
    let partition = mbr::PartitionEntry::efi_system(
        paths::PART_START_LBA,
        disk.metadata()?.len() / paths::SECTOR_SIZE,
    )?;
    read_boot_file(disk, partition, paths::LOADER_ON_ESP)
}

fn read_boot_file<D: ReadWriteSeek>(
    disk: D,
    partition: mbr::PartitionEntry,
    name: &str,
) -> Result<Vec<u8>> {
    let filesystem = FileSystem::new(esp_volume(disk, partition)?, FsOptions::new())
        .context("mounting the EFI system partition to read it back")?;
    let mut bytes = Vec::new();
    filesystem
        .root_dir()
        .open_dir("boot")
        .and_then(|boot| boot.open_file(name))
        .and_then(|mut file| file.read_to_end(&mut bytes))
        .with_context(|| format!("reading {name} back from the image"))?;
    filesystem
        .unmount()
        .context("unmounting the read-back EFI system partition")?;
    Ok(bytes)
}
