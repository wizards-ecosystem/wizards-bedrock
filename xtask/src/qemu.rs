mod boot;
pub(crate) mod boxes;
mod crash;
pub(crate) mod durable;
pub(crate) mod e1000e;
pub(crate) mod echo;
pub(crate) mod network;
pub(crate) mod nvme;
pub(crate) mod replay;
mod selftest;
pub(crate) mod serial;
pub(crate) mod storage;
pub(crate) mod store;
pub(crate) mod takeover;
#[cfg(test)]
mod tests;
mod vmx;

use core::time::Duration;
use std::ffi::OsString;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::Instant;

use anyhow::{Context, Result, ensure};

use crate::paths::{self, Paths, RunDirectory};
use crate::qmp::Qmp;

pub(crate) use self::boot::{boot_check, degraded_check, recovery_check};
pub(crate) use self::crash::crash_log_check;
pub(crate) use self::selftest::run_selftest;
pub(crate) use self::serial::read_record;
pub(crate) use self::vmx::{VMX_SMOKE_PASSED, vmx_smoke};

fn require_kvm() -> Result<()> {
    ensure!(cfg!(target_os = "linux"), "KVM needs a Linux host");
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/kvm")
        .context("opening /dev/kvm for reading and writing")?;
    Ok(())
}

const DEFAULT_INSTALLATION: Option<&str> = if cfg!(windows) {
    Some(r"C:\Program Files\qemu")
} else {
    None
};
const MACHINE_TYPE: &str = "pc-q35-9.2";
const FIRMWARE_DIRECTORIES: &[&str] = &["share", "share/qemu", "share/OVMF", "."];
const CODE_FIRMWARE: &str = "edk2-x86_64-code.fd";
// QEMU packages the x86_64 variable store template under its i386 name.
const VARS_FIRMWARE: &str = "edk2-i386-vars.fd";
const VARS_NAME: &str = "efi-vars.fd";
const DMA_COVERAGE_NAME: &str = "dma-coverage.bin";
const DMA_COVERAGE_BYTES: usize = 48;
const QMP_TIMEOUT: Duration = Duration::from_secs(10);
const EXIT_POLL: Duration = Duration::from_millis(10);
const MAX_LINE_BYTES: u64 = 64 * 1024;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Remapping {
    Present,
    Absent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BlockFixture {
    ReadOnly,
    Scratch,
    Store(u8),
    NvmeBench,
    Boxes,
    // No block device; the caller has written the NVMe namespace.
    Absent,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Nic {
    Virtio,
    E1000e,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Processors {
    One,
    Two,
    Four,
}

impl Processors {
    pub(crate) const fn count(self) -> usize {
        match self {
            Self::One => 1,
            Self::Two => 2,
            Self::Four => 4,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Control {
    Qmp,
    None,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Acceleration {
    Tcg,
    Kvm,
}

#[derive(Clone, PartialEq, Eq, Debug)]
struct Installation {
    acceleration: Acceleration,
    native_4k: bool,
    memory_mib: u32,
    emulator: PathBuf,
    code_firmware: PathBuf,
    vars_firmware: PathBuf,
}

impl Installation {
    fn locate() -> Result<Self> {
        let emulator = std::path::absolute(emulator()?).context("resolving the QEMU path")?;
        let directory = emulator
            .parent()
            .with_context(|| format!("{} has no parent directory", emulator.display()))?;
        Ok(Self {
            acceleration: Acceleration::Tcg,
            native_4k: false,
            memory_mib: 512,
            code_firmware: firmware("QEMU_FIRMWARE_CODE", directory, CODE_FIRMWARE)?,
            vars_firmware: firmware("QEMU_FIRMWARE_VARS", directory, VARS_FIRMWARE)?,
            emulator,
        })
    }

    fn on_kvm(mut self) -> Self {
        self.acceleration = Acceleration::Kvm;
        self
    }

    fn command(
        &self,
        run: &RunDirectory,
        remapping: Remapping,
        processors: Processors,
        block: BlockFixture,
    ) -> Result<Command> {
        self.command_with_network(
            run,
            remapping,
            processors,
            block,
            "hubport,id=wizardnet,hubid=0",
        )
    }

    // The run directory is the working directory because `-acpitable file=` cannot escape a comma.
    fn command_with_network(
        &self,
        run: &RunDirectory,
        remapping: Remapping,
        processors: Processors,
        block: BlockFixture,
        network: &str,
    ) -> Result<Command> {
        self.command_with_nic(run, remapping, processors, block, network, Nic::Virtio)
    }

    fn command_with_nic(
        &self,
        run: &RunDirectory,
        remapping: Remapping,
        processors: Processors,
        block: BlockFixture,
        network: &str,
        nic: Nic,
    ) -> Result<Command> {
        std::fs::copy(&self.vars_firmware, run.path().join(VARS_NAME))
            .with_context(|| format!("copying {}", self.vars_firmware.display()))?;
        std::fs::write(
            run.path().join(crate::platform_acpi::DMA_HANDOFF_FILE),
            crate::platform_acpi::dma_handoff_table(),
        )
        .context("writing the DMA handoff table")?;
        let namespace = run.path().join(paths::NVME_IMAGE_NAME);
        let serial = match block {
            BlockFixture::Store(_) => ::nvme::STORE_SCRATCH_SERIAL,
            BlockFixture::NvmeBench => {
                storage::write_nvme_bench_namespace(&namespace, self.native_4k)?;
                "wizard0"
            }
            BlockFixture::ReadOnly | BlockFixture::Scratch | BlockFixture::Boxes => {
                storage::write_namespace(&namespace)?;
                "wizard0"
            }
            BlockFixture::Absent => "wizard0",
        };
        let geometry = if self.native_4k {
            ",logical_block_size=4096,physical_block_size=4096"
        } else {
            ""
        };
        let device = format!("nvme,serial={serial},drive=wizardnvm{geometry}");

        let code = self.code_firmware.to_string_lossy().replace(',', ",,");
        let mut command = Command::new(&self.emulator);
        let (acceleration, machine, cpu) = match self.acceleration {
            Acceleration::Tcg => (
                "tcg",
                MACHINE_TYPE.to_owned(),
                "max,hypervisor=on,tcg-cpuid=on,x-vendor-cpuid-only=off",
            ),
            // Interrupt remapping needs the I/O APIC in QEMU.
            Acceleration::Kvm => (
                "kvm",
                format!("{MACHINE_TYPE},kernel-irqchip=split"),
                "host,hypervisor=on,migratable=off,vmware-cpuid-freq=off",
            ),
        };
        command
            .current_dir(run.path())
            .args([
                "-no-user-config",
                "-accel",
                acceleration,
                "-machine",
                &machine,
            ])
            .args(["-cpu", cpu, "-m", &format!("{}M", self.memory_mib)])
            .args(["-smp", &processors.count().to_string()]);
        if self.acceleration == Acceleration::Kvm {
            // Host faults on untouched guest memory would count against the kernel's timings.
            command.arg("-mem-prealloc");
        }
        if remapping == Remapping::Present {
            // Caching mode caches not-present DMA entries, so every mapping change is invalidated.
            command.args(["-device", "intel-iommu,intremap=on,eim=on,caching-mode=on"]);
            std::fs::write(run.path().join(DMA_COVERAGE_NAME), dma_coverage_table())
                .context("writing the DMA coverage table")?;
            // QEMU 9.2 emits a scoped DRHD though its unit sees every request; this names it.
            command.args(["-acpitable", &format!("file={DMA_COVERAGE_NAME}")]);
        }
        // The IOMMU precedes the bridge and storage; the bridge fails a bus-zero-only scan.
        command
            .args(["-device", "pci-bridge,id=behind,chassis_nr=1"])
            .args(["-device", "pcie-root-port,id=blockport,chassis=2"])
            .args([
                "-acpitable",
                &format!("file={}", crate::platform_acpi::DMA_HANDOFF_FILE),
            ])
            .args(["-drive", &format!("if=pflash,format=raw,readonly=on,file={code}")])
            .args(["-drive", &format!("if=pflash,format=raw,file={VARS_NAME}")])
            .args(["-drive", &format!("format=raw,file={}", paths::IMAGE_NAME)])
            // The first controller has no namespace, so the kernel must retire it for its sibling.
            .args(["-device", "nvme,serial=wizard-empty"])
            .args([
                "-drive",
                &format!("if=none,id=wizardnvm,format=raw,file={}", paths::NVME_IMAGE_NAME),
            ])
            .args(["-device", &device])
            .args(["-netdev", network])
            .args(["-device", match nic {
                Nic::Virtio => "virtio-net-pci,netdev=wizardnet,disable-legacy=on,romfile=",
                Nic::E1000e => "e1000e,netdev=wizardnet,romfile=",
            }]);
        if remapping == Remapping::Present && nic == Nic::Virtio {
            command.args(["-global", "virtio-net-pci.iommu_platform=on"]);
        }
        match block {
            BlockFixture::ReadOnly | BlockFixture::Store(_) | BlockFixture::NvmeBench => {
                if let BlockFixture::Store(step) = block {
                    std::fs::write(
                        run.path().join("nvme-scratch.bin"),
                        crate::platform_acpi::nvme_scratch_table(step),
                    )
                    .context("provisioning the NVMe scratch handoff")?;
                    command.args(["-acpitable", "file=nvme-scratch.bin"]);
                }
                command.args([
                    "-blockdev",
                    "driver=null-co,node-name=wizardblk,size=1048576,read-only=on,read-zeroes=on",
                ]);
            }
            BlockFixture::Boxes => {
                command.args([
                    "-blockdev",
                    &format!(
                        "driver=raw,node-name=wizardblk,read-only=on,file.driver=file,file.filename={}",
                        boxes::MEDIA_NAME
                    ),
                ]);
            }
            BlockFixture::Scratch => {
                use crate::platform_acpi::{BLOCK_SCRATCH_FILE, block_scratch_table};
                std::fs::write(run.path().join(BLOCK_SCRATCH_FILE), block_scratch_table())
                    .context("writing the block scratch handoff")?;
                command.args(["-acpitable", &format!("file={BLOCK_SCRATCH_FILE}")]);
                command.args([
                    "-drive",
                    &format!(
                        "if=none,id=wizardblk,format=raw,file={},cache=writeback",
                        storage::SCRATCH_IMAGE_NAME
                    ),
                ]);
            }
            BlockFixture::Absent => return Ok(command),
        }
        command.args(["-device", "virtio-blk-pci,drive=wizardblk,disable-legacy=on,iommu_platform=on,bus=blockport,num-queues=4"]);
        Ok(command)
    }
}

fn emulator() -> Result<PathBuf> {
    let name = format!("qemu-system-x86_64{}", std::env::consts::EXE_SUFFIX);
    if let Some(path) = std::env::var_os("QEMU").map(PathBuf::from) {
        ensure!(
            path.is_file(),
            "QEMU names {}, which is not a file",
            path.display()
        );
        return Ok(path);
    }
    if let Some(directory) = std::env::var_os("QEMU_DIR").map(PathBuf::from) {
        let path = directory.join(&name);
        ensure!(path.is_file(), "QEMU_DIR holds no {}", path.display());
        return Ok(path);
    }
    let search = std::env::var_os("PATH").unwrap_or_default();
    DEFAULT_INSTALLATION
        .map(PathBuf::from)
        .into_iter()
        .chain(std::env::split_paths(&search))
        .map(|directory| directory.join(&name))
        .find(|candidate| candidate.is_file())
        .with_context(|| {
            format!("{name} is not on PATH; set QEMU to it or QEMU_DIR to its directory")
        })
}

// An FHS install keeps the emulator in `<prefix>/bin` and its firmware under `<prefix>/share`.
fn firmware(variable: &str, emulator_directory: &Path, name: &str) -> Result<PathBuf> {
    if let Some(path) = std::env::var_os(variable).map(PathBuf::from) {
        ensure!(
            path.is_file(),
            "{variable} names {}, which is not a file",
            path.display()
        );
        return Ok(path);
    }
    let prefix = emulator_directory
        .parent()
        .filter(|_| emulator_directory.ends_with("bin"));
    core::iter::once(emulator_directory)
        .chain(prefix)
        .flat_map(|root| {
            FIRMWARE_DIRECTORIES
                .iter()
                .map(move |directory| root.join(directory))
        })
        .map(|directory| directory.join(name))
        .find(|candidate| candidate.is_file())
        .with_context(|| {
            format!(
                "UEFI firmware {name} is not beside {}; set {variable} to it",
                emulator_directory.display()
            )
        })
}

fn dma_coverage_table() -> [u8; DMA_COVERAGE_BYTES] {
    let mut table = [0u8; DMA_COVERAGE_BYTES];
    table[0..4].copy_from_slice(b"WZDM");
    table[4..8].copy_from_slice(&(DMA_COVERAGE_BYTES as u32).to_le_bytes());
    table[8] = 1;
    table[10..16].copy_from_slice(b"WIZARD");
    table[16..24].copy_from_slice(b"BEDROCK ");
    table[24..28].copy_from_slice(&1u32.to_le_bytes());
    table[28..32].copy_from_slice(b"WZRD");
    table[32..36].copy_from_slice(&1u32.to_le_bytes());
    table[40..48].copy_from_slice(&0xfed9_0000u64.to_le_bytes());
    table[9] = 0u8.wrapping_sub(table.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)));
    table
}

// QEMU's status is printed only: a non-zero one usually means the user closed the window.
pub(crate) fn run(run: &RunDirectory, extra: &[OsString]) -> Result<()> {
    let installation = Installation::locate()?;
    println!("[xtask] launching QEMU (serial on stdio, close the window to exit)");
    let status = installation
        .command(
            run,
            Remapping::Present,
            Processors::Two,
            BlockFixture::ReadOnly,
        )?
        .args(["-serial", "stdio"])
        .args(extra)
        .status()
        .with_context(|| format!("could not launch {}", installation.emulator.display()))?;
    if !status.success() {
        println!("[xtask] QEMU exited with {status}");
    }
    Ok(())
}

pub(crate) fn block_bench(paths: &Paths, image: &Path) -> Result<()> {
    let mut ratios = [0.0; 3];
    for ratio in &mut ratios {
        let run = RunDirectory::create(paths)?;
        std::fs::copy(image, run.image()).context("copying the block benchmark image")?;
        *ratio = block_sample(&run)?;
    }
    ratios.sort_by(f64::total_cmp);
    let median = ratios[1];
    println!(
        "[xtask] median fenced throughput: {:.2}% of kernel",
        median * 100.0
    );
    ensure!(
        (0.9..=1.1).contains(&median),
        "median fenced throughput was outside 90% to 110% of the kernel baseline"
    );
    Ok(())
}

fn block_sample(run: &RunDirectory) -> Result<f64> {
    use boot_record::Record;
    use native_abi::witness::{LOADER_AGREED, block_bench};

    let command = Installation::locate()?.command(
        run,
        Remapping::Present,
        Processors::Four,
        BlockFixture::ReadOnly,
    )?;
    let mut machine = Machine::launch(command, Control::None)?;
    let deadline = Instant::now() + Duration::from_secs(120);
    let mut kernel = None;
    let mut fenced = None;
    let mut producers = None;
    loop {
        match machine.next(deadline)? {
            Event::Line(line) => {
                serial::require_no_panic(&line, "block benchmark")?;
                if let Some(reason) = line.strip_prefix("[warn ] block-bench: failed ") {
                    anyhow::bail!("block benchmark failed: {reason}");
                }
                if let Some(fields) =
                    line.strip_prefix("[info ] block-bench: kernel queues=4 batch=32 requests=")
                    && let Some((requests, elapsed)) = fields.split_once(" elapsed_ns=")
                {
                    let requests: u64 = requests
                        .parse()
                        .context("reading the block request count")?;
                    let elapsed: u64 = elapsed
                        .parse()
                        .context("reading the kernel sample duration")?;
                    let expected = (block_bench::LANES * block_bench::ROUNDS * 32) as u64;
                    ensure!(
                        requests == expected && elapsed > 0,
                        "invalid kernel block sample"
                    );
                    kernel = Some((requests, elapsed));
                }
                if let Some(mask) = line.strip_prefix("[info ] block-bench: fenced processors=0x") {
                    producers = Some(
                        u64::from_str_radix(mask, 16)
                            .context("reading the fenced processor mask")?,
                    );
                }
                if let Some(Record::Exit(exit)) = read_record(&line)? {
                    if let Some(elapsed) = block_bench::decode(exit.status) {
                        fenced = Some(elapsed);
                    }
                    if exit.status == LOADER_AGREED {
                        let (requests, kernel) = kernel.context("missing kernel block sample")?;
                        let fenced = fenced.context("missing fenced block sample")?;
                        let producers = producers.context("missing fenced processor mask")?;
                        ensure!(
                            producers.count_ones() as usize == block_bench::LANES,
                            "fenced workers did not measure on four processors"
                        );
                        let ratio = kernel as f64 / fenced as f64;
                        println!(
                            "[xtask] batch 32: kernel {:.0} reads/s, fenced {:.0} reads/s ({:.2}% of kernel)",
                            requests as f64 * 1e9 / kernel as f64,
                            requests as f64 * 1e9 / fenced as f64,
                            ratio * 100.0,
                        );
                        return Ok(ratio);
                    }
                }
            }
            Event::Exited(status) => {
                anyhow::bail!("QEMU exited before the block comparison ({status})")
            }
            Event::TimedOut => anyhow::bail!("timed out waiting for the block comparison"),
        }
    }
}

pub(crate) fn debug(run: &RunDirectory, port: u16) -> Result<Child> {
    let installation = Installation::locate()?;
    installation
        .command(
            run,
            Remapping::Present,
            Processors::One,
            BlockFixture::ReadOnly,
        )?
        .args(["-S", "-gdb", &format!("tcp:127.0.0.1:{port}")])
        .args(["-display", "none", "-serial", "null", "-no-reboot"])
        .spawn()
        .with_context(|| format!("could not launch {}", installation.emulator.display()))
}

#[derive(Debug)]
enum Event {
    Line(String),
    Exited(ExitStatus),
    TimedOut,
}

#[derive(Debug)]
struct Machine {
    child: Child,
    lines: Receiver<Result<String>>,
    qmp: Option<Qmp>,
}

impl Machine {
    fn launch(command: Command, control: Control) -> Result<Self> {
        Self::launch_named(command, control, "")
    }

    // `name` starts each line of the machine that is shown.
    fn launch_named(mut command: Command, control: Control, name: &str) -> Result<Self> {
        let listener = match control {
            Control::Qmp => Some(TcpListener::bind("127.0.0.1:0").context("binding QMP")?),
            Control::None => None,
        };
        if let Some(listener) = &listener {
            let port = listener
                .local_addr()
                .context("reading the QMP port")?
                .port();
            command.args(["-qmp", &format!("tcp:127.0.0.1:{port}")]);
        }
        let mut child = command
            .args(["-display", "none", "-no-reboot", "-serial", "stdio"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .context("could not launch QEMU")?;
        let stdout = child.stdout.take().context("taking QEMU's stdout")?;
        let mut machine = Self {
            child,
            lines: read_lines(stdout, name.to_owned()),
            qmp: None,
        };
        if let Some(listener) = listener {
            let deadline = Instant::now() + QMP_TIMEOUT;
            machine.qmp = Some(Qmp::accept(&listener, &mut machine.child, deadline)?);
        }
        Ok(machine)
    }

    fn next(&mut self, deadline: Instant) -> Result<Event> {
        let wait = deadline.saturating_duration_since(Instant::now());
        if wait.is_zero() {
            return Ok(Event::TimedOut);
        }
        match self.lines.recv_timeout(wait) {
            Ok(line) => line.map(Event::Line),
            Err(RecvTimeoutError::Timeout) => Ok(Event::TimedOut),
            Err(RecvTimeoutError::Disconnected) => self.wait_for_exit(deadline),
        }
    }

    fn wait_for_exit(&mut self, deadline: Instant) -> Result<Event> {
        loop {
            if let Some(status) = self
                .child
                .try_wait()
                .context("polling QEMU after serial EOF")?
            {
                return Ok(Event::Exited(status));
            }
            let wait = deadline.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                return Ok(Event::TimedOut);
            }
            std::thread::sleep(wait.min(EXIT_POLL));
        }
    }

    fn qmp(&mut self) -> Result<&mut Qmp> {
        self.qmp.as_mut().context("this machine has no QMP session")
    }

    // Registers are the only hang evidence when the serial log is empty.
    fn report_hang(&mut self) {
        let Ok(qmp) = self.qmp() else {
            return;
        };
        let Ok(state) = qmp.human("info registers") else {
            println!("[xtask] no monitor reply: where the kernel hung is unknown");
            return;
        };
        for line in state
            .lines()
            .filter(|line| line.contains("RIP=") || line.contains("RSP="))
        {
            println!("[xtask] hung at: {}", line.trim());
        }
        let Some(rip) = state
            .split_whitespace()
            .find_map(|word| word.strip_prefix("RIP="))
        else {
            return;
        };
        if let Ok(code) = qmp.human(&format!("x/8i 0x{rip}")) {
            for line in code
                .lines()
                .filter(|line| line.trim_start().starts_with("0x"))
            {
                println!("[xtask] hung in:  {}", line.trim());
            }
        }
    }
}

impl Drop for Machine {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_lines(output: impl Read + Send + 'static, name: String) -> Receiver<Result<String>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(output);
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = (&mut reader)
                .take(MAX_LINE_BYTES)
                .read_until(b'\n', &mut line);
            match read {
                Ok(0) => return,
                Ok(_) if line.ends_with(b"\n") => {
                    println!("{name}{}", serial::escaped(&line));
                    let text = String::from_utf8_lossy(&line);
                    let text = text.trim_end_matches(['\r', '\n']).to_string();
                    if sender.send(Ok(text)).is_err() {
                        return;
                    }
                }
                Ok(_) if line.len() as u64 == MAX_LINE_BYTES => {
                    let _ = sender.send(Err(anyhow::anyhow!("a serial line exceeded its limit")));
                    return;
                }
                Ok(_) => println!("{name}{}", serial::escaped(&line)),
                Err(error) => {
                    let _ = sender.send(Err(error).context("reading QEMU's serial output"));
                    return;
                }
            }
        }
    });
    receiver
}
