use std::fs::File;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::cargo::Profile;

pub(crate) const KERNEL_PACKAGE: &str = "wizard-kernel";
pub(crate) const WITNESS_PACKAGE: &str = "ring3-witness";
pub(crate) const LOADER_BINARY: &str = "bedrock-loader";
pub(crate) const BOXES_BINARY: &str = "bedrock-boxes";
pub(crate) const NETWORK_BINARY: &str = "bedrock-network";
pub(crate) const REPLAY_BINARY: &str = "bedrock-replay";
pub(crate) const DURABLE_BINARY: &str = "bedrock-durable";
pub(crate) const TAKEOVER_BINARY: &str = "bedrock-takeover";
// Every package that builds only for the bare-metal target.
pub(crate) const TARGET_PACKAGES: &[&str] =
    &["wost", KERNEL_PACKAGE, "witness-rt", WITNESS_PACKAGE];
pub(crate) const KERNEL_TARGET: &str = "x86_64-unknown-none";
pub(crate) const SELFTEST_FEATURE: &str = "selftest";
pub(crate) const SELFTEST_FEATURE_SPEC: &str = "wizard-kernel/selftest";
// Each must match its `path:` or `module_path:` line in boot/limine.conf.
pub(crate) const KERNEL_ON_ESP: &str = "wizard-kernel.elf";
pub(crate) const WITNESS_ON_ESP: &str = "witness.elf";
pub(crate) const LOADER_ON_ESP: &str = "loader.bin";
pub(crate) const IMAGE_NAME: &str = "bedrock.img";
pub(crate) const NVME_IMAGE_NAME: &str = "nvme.img";
pub(crate) const DISK_MIB: u64 = 64;
pub(crate) const SECTOR_SIZE: u64 = 512;
pub(crate) const PART_START_LBA: u64 = 2048;
pub(crate) const ESP_LABEL: [u8; 11] = *b"WIZARD-ESP ";
const QEMU_RUNS: &str = "qemu-runs";
const WITNESS_TARGET: &str = "witness";
const VM_DIRECTORY: &str = "vm";

#[derive(Clone, PartialEq, Eq, Debug)]
pub(crate) struct Paths {
    root: PathBuf,
    target_dir: PathBuf,
}

impl Paths {
    // `build.target-dir` in a cargo config is not honoured; set CARGO_TARGET_DIR instead.
    pub(crate) fn discover() -> Result<Self> {
        let current = std::env::current_dir().context("reading the current directory")?;
        let root = current
            .ancestors()
            .find(|path| {
                path.join("xtask/Cargo.toml").is_file() && path.join("boot/limine.conf").is_file()
            })
            .with_context(|| format!("no Bedrock workspace above {}", current.display()))?
            .to_path_buf();
        let target_dir = match std::env::var_os("CARGO_TARGET_DIR") {
            Some(directory) => root.join(directory),
            None => root.join("target"),
        };
        Ok(Self { root, target_dir })
    }

    pub(crate) fn root(&self) -> &Path {
        &self.root
    }

    pub(crate) fn target_dir(&self) -> &Path {
        &self.target_dir
    }

    pub(crate) fn kernel_elf(&self, profile: Profile) -> PathBuf {
        self.target_dir
            .join(KERNEL_TARGET)
            .join(profile.directory())
            .join(KERNEL_PACKAGE)
    }

    // Its own target directory, so the witness's flags never invalidate the kernel's artifacts.
    pub(crate) fn witness_target_dir(&self) -> PathBuf {
        self.target_dir.join(WITNESS_TARGET)
    }

    pub(crate) fn witness_elf(&self, binary: &str) -> PathBuf {
        self.witness_target_dir()
            .join(KERNEL_TARGET)
            .join(Profile::Release.directory())
            .join(binary)
    }

    pub(crate) fn image(&self) -> PathBuf {
        self.target_dir.join(IMAGE_NAME)
    }

    pub(crate) fn vm_dir(&self) -> PathBuf {
        self.root.join(VM_DIRECTORY)
    }

    pub(crate) fn limine_efi(&self) -> PathBuf {
        self.root.join("boot").join("limine").join("BOOTX64.EFI")
    }

    pub(crate) fn limine_conf(&self) -> PathBuf {
        self.root.join("boot").join("limine.conf")
    }

    pub(crate) fn limine_checksums(&self) -> PathBuf {
        self.root.join("boot").join("limine").join("CHECKSUMS")
    }

    pub(crate) fn tla_checksums(&self) -> PathBuf {
        self.root.join("tools").join("tla").join("CHECKSUMS")
    }

    pub(crate) fn tla_jar(&self) -> PathBuf {
        self.root.join("tools").join("tla").join("tla2tools.jar")
    }
}

pub(crate) fn create_read_write(path: &Path) -> std::io::Result<File> {
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
}

#[derive(Debug)]
pub(crate) struct RunDirectory {
    path: PathBuf,
}

impl RunDirectory {
    pub(crate) fn create(paths: &Paths) -> Result<Self> {
        let path = reserve_directory(&paths.target_dir.join(QEMU_RUNS))?;
        Ok(Self { path })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    pub(crate) fn image(&self) -> PathBuf {
        self.path.join(IMAGE_NAME)
    }
}

#[expect(
    clippy::std_instead_of_core,
    reason = "core::io::ErrorKind is unstable"
)]
pub(crate) fn reserve_directory(parent: &Path) -> Result<PathBuf> {
    std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    // PIDs can coincide across namespaces sharing a target directory.
    let mut sequence = 0_u64;
    loop {
        let path = parent.join(format!("{}-{sequence}", std::process::id()));
        match std::fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => sequence += 1,
            Err(error) => {
                return Err(error).with_context(|| format!("creating {}", path.display()));
            }
        }
    }
}

impl Drop for RunDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

#[cfg(test)]
mod tests {
    use super::{Paths, RunDirectory};
    use anyhow::Result;

    #[test]
    fn reserving_a_second_run_preserves_the_first_disk() -> Result<()> {
        let paths = Paths::discover()?;
        let first = RunDirectory::create(&paths)?;
        std::fs::write(first.image(), b"checkpoint")?;
        let other = RunDirectory::create(&paths)?;
        assert_ne!(first.path(), other.path());
        drop(other);
        assert_eq!(std::fs::read(first.image())?, b"checkpoint");
        Ok(())
    }
}
