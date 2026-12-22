use core::time::Duration;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};

use crate::linux_image::{archive, inputs::Inputs, tree::Node};
use crate::paths::{Paths, RunDirectory};

const PROGRAM: &str = "firecracker";
const SOCKET: &str = "api.sock";
const RESTORES: usize = 16;
const PATIENCE: Duration = Duration::from_secs(60);
const CONFIGURATION: &str = r#"{
  "boot-source": {
    "kernel_image_path": "kernel",
    "initrd_path": "initramfs",
    "boot_args": "console=ttyS0 reboot=k panic=1 pci=off rdinit=/bin/busybox -- sleep 1000000"
  },
  "drives": [],
  "machine-config": { "vcpu_count": 1, "mem_size_mib": 128 }
}"#;
// The guest's kernel prints this as it leaves its own start for the first program.
const BOOTED: &str = "Run /bin/busybox as init process";

struct Microvm(Child);

impl Microvm {
    fn launch(directory: &Path, arguments: &[&str], output: Stdio) -> Result<Self> {
        let _ = fs::remove_file(directory.join(SOCKET));
        let program = directory.join(PROGRAM);
        Command::new(&program)
            .args(["--api-sock", SOCKET])
            .args(arguments)
            .current_dir(directory)
            .stdin(Stdio::null())
            .stdout(output)
            .spawn()
            .map(Self)
            .with_context(|| format!("starting {}", program.display()))
    }
}

impl Drop for Microvm {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

// Times restores of one booted microVM from its snapshot, as the request that loads and resumes it.
pub(crate) fn measure(paths: &Paths, initramfs: &[u8]) -> Result<()> {
    let run = RunDirectory::create(paths)?;
    let directory = run.path();
    install(paths, directory, initramfs)?;
    let mut booted = Microvm::launch(
        directory,
        &["--config-file", "configuration.json"],
        Stdio::piped(),
    )?;
    await_boot(&mut booted)?;
    request(directory, "PATCH", "vm", r#"{"state": "Paused"}"#)?;
    request(
        directory,
        "PUT",
        "snapshot/create",
        r#"{"snapshot_type": "Full", "snapshot_path": "state", "mem_file_path": "memory"}"#,
    )?;
    drop(booted);

    let mut times = Vec::new();
    for _ in 0..RESTORES {
        let _restored = Microvm::launch(directory, &[], Stdio::null())?;
        let deadline = Instant::now() + PATIENCE;
        while !directory.join(SOCKET).exists() {
            ensure!(Instant::now() < deadline, "a microVM never listened");
            std::thread::sleep(Duration::from_millis(1));
        }
        times.push(request(
            directory,
            "PUT",
            "snapshot/load",
            r#"{"snapshot_path": "state", "resume_vm": true,
                "mem_backend": {"backend_type": "File", "backend_path": "memory"}}"#,
        )?);
    }
    println!("[xtask] microVM snapshot restores on this machine (ns) {times:?}");
    Ok(())
}

fn install(paths: &Paths, directory: &Path, initramfs: &[u8]) -> Result<()> {
    let inputs = Inputs::open(paths)?;
    let release = archive::gunzip(&inputs.read("microvm")?)
        .and_then(|tar| archive::read_tar(&tar))
        .context("unpacking the microVM monitor")?;
    let program = release.entries().iter().find_map(|(path, entry)| {
        let name = path.rsplit('/').next()?;
        match &entry.node {
            Node::File(bytes) if name.starts_with("firecracker-v") && entry.mode & 1 != 0 => {
                Some(bytes)
            }
            _ => None,
        }
    });
    let program = program.context("the release has no microVM monitor")?;
    let kernel = inputs.read("microvm-kernel")?;
    for (name, bytes) in [
        (PROGRAM, program.as_slice()),
        ("kernel", &kernel),
        ("initramfs", initramfs),
        ("configuration.json", CONFIGURATION.as_bytes()),
    ] {
        fs::write(directory.join(name), bytes).with_context(|| format!("writing {name}"))?;
    }
    let status = Command::new("chmod")
        .arg("+x")
        .arg(directory.join(PROGRAM))
        .status()
        .context("running chmod")?;
    ensure!(status.success(), "chmod failed: {status}");
    Ok(())
}

fn await_boot(microvm: &mut Microvm) -> Result<()> {
    let output = microvm.0.stdout.take().context("reading the microVM")?;
    let (sender, lines) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(output).split(b'\n').map_while(Result::ok) {
            let _ = sender.send(String::from_utf8_lossy(&line).into_owned());
        }
    });
    let deadline = Instant::now() + PATIENCE;
    let mut last = String::new();
    loop {
        match lines.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(line) if line.contains(BOOTED) => return Ok(()),
            Ok(line) => last = line,
            Err(_) => bail!("the microVM did not boot; its last line was {last:?}"),
        }
    }
}

fn request(directory: &Path, method: &str, resource: &str, body: &str) -> Result<u64> {
    let output = Command::new("curl")
        .args(["--fail", "--silent", "--show-error"])
        .args(["--output", "answer", "--write-out", "%{time_total}"])
        .args(["--unix-socket", SOCKET, "--request", method])
        .args(["--header", "Content-Type: application/json"])
        .args(["--data", body])
        .arg(format!("http://localhost/{resource}"))
        .current_dir(directory)
        .output()
        .context("running curl")?;
    ensure!(
        output.status.success(),
        "the microVM refused {method} /{resource}: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let seconds: f64 = core::str::from_utf8(&output.stdout)?
        .trim()
        .parse()
        .context("reading the time curl took")?;
    Ok(Duration::from_secs_f64(seconds).as_nanos() as u64)
}
