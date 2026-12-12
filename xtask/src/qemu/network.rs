use core::time::Duration;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use boot_record::Record;
use native_abi::witness::{LOADER_AGREED, network};

use super::{BlockFixture, Control, Event, Installation, Machine, Processors, Remapping, serial};
use crate::paths::{Paths, RunDirectory};

const DEADLINE: Duration = Duration::from_secs(30);

pub(crate) fn exercise(run: &RunDirectory) -> Result<()> {
    let listener = TcpListener::bind("127.0.0.1:0").context("binding the Ethernet frame peer")?;
    let backend = format!("socket,id=wizardnet,connect={}", listener.local_addr()?);
    let command = Installation::locate()?.command_with_network(
        run,
        Remapping::Present,
        Processors::Four,
        BlockFixture::ReadOnly,
        &backend,
    )?;
    let mut machine = Machine::launch(command, Control::None)?;
    let deadline = Instant::now() + DEADLINE;
    let mut peer = crate::qmp::wait_for_connection(&listener, &mut machine.child, deadline)
        .context("connecting the Ethernet frame peer")?;
    peer.set_read_timeout(Some(DEADLINE))?;
    peer.set_write_timeout(Some(DEADLINE))?;
    peer.set_nodelay(true)?;
    let frames = exchange(&mut peer);
    let mut drivers = 0;
    let mut supervisor = false;
    loop {
        match machine.next(deadline)? {
            Event::Line(line) => {
                serial::require_no_panic(&line, "VirtIO network witness")?;
                if let Some(Record::Exit(exit)) = serial::read_record(&line)? {
                    match exit.status {
                        network::DRIVER_AGREED => drivers += 1,
                        network::SUPERVISOR_AGREED => {
                            ensure!(
                                !supervisor && drivers == network::ROUNDS,
                                "unexpected VirtIO supervisor verdict"
                            );
                            supervisor = true;
                        }
                        LOADER_AGREED => {
                            frames?;
                            ensure!(
                                supervisor && drivers == network::ROUNDS,
                                "incomplete VirtIO network handoff"
                            );
                            println!(
                                "[xtask] exchanged {} frames in each direction across {drivers} VirtIO driver generations",
                                drivers * network::BATCH
                            );
                            return Ok(());
                        }
                        _ => {
                            frames.with_context(|| {
                                format!("VirtIO network witness exited with {:#x}", exit.status)
                            })?;
                            bail!("VirtIO network witness exited with {:#x}", exit.status);
                        }
                    }
                }
            }
            Event::Exited(status) => {
                bail!("QEMU exited before the VirtIO network handoff ({status})")
            }
            Event::TimedOut => {
                frames?;
                bail!("timed out waiting for the VirtIO network handoff");
            }
        }
    }
}

fn exchange(peer: &mut TcpStream) -> Result<()> {
    const LENGTH: [u8; 4] = (network::FRAME_BYTES as u32).to_be_bytes();
    let mut buffer = [0; 1514];
    for round in 0..network::ROUNDS {
        for member in 0..network::BATCH {
            let frame = read_frame(peer, &mut buffer)
                .with_context(|| format!("reading TX round {round} member {member}"))?;
            ensure!(
                frame == network::frame(round, member, false),
                "incorrect TX frame {round}/{member}"
            );
            let reply = network::frame(round, member, true);
            peer.write_all(&LENGTH)?;
            peer.write_all(&reply)?;
        }
    }
    Ok(())
}

fn read_frame<'buffer>(peer: &mut TcpStream, buffer: &'buffer mut [u8]) -> Result<&'buffer [u8]> {
    loop {
        let mut length = [0; 4];
        peer.read_exact(&mut length)?;
        let bytes = u32::from_be_bytes(length) as usize;
        let frame = buffer
            .get_mut(..bytes)
            .context("oversized Ethernet frame")?;
        peer.read_exact(frame)?;
        if network::is_witness_frame(frame) {
            return Ok(&buffer[..bytes]);
        }
    }
}

pub(crate) fn bench(run: &RunDirectory, paths: &Paths) -> Result<()> {
    #[cfg(target_os = "linux")]
    {
        let mut ratios = [0.0; 3];
        for ratio in &mut ratios {
            *ratio = sample_with_tap(run, paths)?;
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
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (run, paths);
        bail!("the VirtIO network benchmark requires Linux multiqueue TAP");
    }
}

#[cfg(target_os = "linux")]
fn sample_with_tap(run: &RunDirectory, paths: &Paths) -> Result<f64> {
    use core::sync::atomic::{AtomicBool, Ordering};
    use std::net::UdpSocket;
    use std::process::Command;

    let installation = Installation::locate()?;
    let tap = installation.command_with_network(
        run,
        Remapping::Present,
        Processors::Four,
        BlockFixture::ReadOnly,
        "BEDROCK_NETWORK_TAP",
    )?;
    let deadline = Instant::now() + DEADLINE;
    let mut peers = Vec::new();
    let mut ports = Vec::new();
    for _ in 0..network::LANES {
        let peer =
            UdpSocket::bind(("127.0.0.1", 0)).context("binding the isolated Ethernet peer")?;
        ports.push(peer.local_addr()?.port().to_string());
        peers.push(peer);
    }
    let script = paths.root().join("tools/qemu/network-tap.py");
    let mut command = Command::new("python3");
    command
        .current_dir(run.path())
        .arg(script)
        .args(["connect", &ports.join(":")])
        .arg(tap.get_program())
        .args(tap.get_args())
        .args(["-global", "virtio-net-pci.mq=on"])
        .args(["-global", "virtio-net-pci.vectors=5"]);
    let mut machine = Machine::launch(command, Control::None)?;
    let stopped = AtomicBool::new(false);
    std::thread::scope(|scope| {
        let stopped = &stopped;
        let exchanges: Vec<_> = peers
            .into_iter()
            .enumerate()
            .map(|(lane, peer)| scope.spawn(move || exchange_tap(peer, lane, deadline, stopped)))
            .collect();
        let sample = sample_verdict(&mut machine, deadline);
        drop(machine);
        if sample.is_err() {
            stopped.store(true, Ordering::Relaxed);
        }
        let mut frames = Ok(());
        for exchange in exchanges {
            let result = exchange
                .join()
                .map_err(|_| anyhow::anyhow!("the Ethernet peer panicked"))?;
            frames = frames.and(result);
        }
        let (baseline, fenced) = sample.with_context(|| match &frames {
            Ok(()) => "the network comparison failed".to_owned(),
            Err(error) => format!("the network comparison failed, Ethernet peer: {error:#}"),
        })?;
        frames?;
        let ratio = baseline as f64 / fenced as f64;
        let frames = network::LANES * network::BATCH * network::SAMPLES;
        println!(
            "[xtask] batch 32: kernel {:.0} verified frames/s in each direction, fenced {:.0} ({:.2}% of kernel)",
            frames as f64 * 1e9 / baseline as f64,
            frames as f64 * 1e9 / fenced as f64,
            ratio * 100.0,
        );
        Ok(ratio)
    })
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::std_instead_of_core,
    reason = "core::io::ErrorKind is unstable"
)]
fn exchange_tap(
    peer: std::net::UdpSocket,
    lane: usize,
    deadline: Instant,
    stopped: &core::sync::atomic::AtomicBool,
) -> Result<()> {
    use core::sync::atomic::Ordering;
    use std::io::ErrorKind;

    let mut buffer = [0; 1514];
    peer.set_read_timeout(Some(Duration::from_millis(100)))?;
    for round in 0..=network::RECONNECT {
        for member in 0..network::BATCH {
            let (bytes, from) = loop {
                let result = peer.recv_from(&mut buffer);
                if result.as_ref().is_err_and(|error| {
                    matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
                }) {
                    if stopped.load(Ordering::Relaxed) {
                        return Ok(());
                    }
                    if Instant::now() < deadline {
                        continue;
                    }
                }
                break result.with_context(|| {
                    format!("receiving Ethernet lane {lane} round {round} frame {member}")
                })?;
            };
            ensure!(
                buffer[..bytes] == network::shard_frame(round, lane, member, false),
                "incorrect Ethernet lane {lane} round {round} frame {member}"
            );
            let reply = network::shard_frame(round, lane, member, true);
            if round == 0 && member == 0 {
                ensure!(from.ip().is_loopback(), "Ethernet peer is not local");
                peer.connect(from)?;
            }
            ensure!(
                peer.send(&reply)? == reply.len(),
                "incomplete Ethernet reply"
            );
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn sample_verdict(machine: &mut Machine, deadline: Instant) -> Result<(u64, u64)> {
    let mut baseline = None;
    let mut fenced = None;
    let mut generations = 0;
    let mut replacement = false;
    let expected = network::LANES * network::BATCH * network::SAMPLES;
    loop {
        match machine.next(deadline)? {
            Event::Line(line) => {
                serial::require_no_panic(&line, "VirtIO network benchmark")?;
                if let Some(reason) = line.strip_prefix("[warn ] net-bench: failed ") {
                    bail!("VirtIO network benchmark failed: {reason}");
                }
                if let Some(fields) =
                    line.strip_prefix("[info ] net-bench: kernel pairs=4 batch=32 frames=")
                {
                    let (frames, tail) = fields
                        .split_once(" elapsed_ns=")
                        .context("missing kernel duration")?;
                    let (elapsed, mask) = tail
                        .split_once(" processors=")
                        .context("missing kernel processor mask")?;
                    let elapsed = elapsed.parse::<u64>()?;
                    ensure!(
                        baseline.is_none()
                            && frames.parse::<usize>()? == expected
                            && elapsed > 0
                            && mask == "0xf",
                        "invalid kernel network sample"
                    );
                    baseline = Some(elapsed);
                }
                if let Some(fields) = line.strip_prefix("[info ] net-bench: fenced generation=") {
                    let (generation, mask) = fields
                        .split_once(" processors=")
                        .context("missing fenced processor mask")?;
                    generations += 1;
                    ensure!(
                        generation.parse::<usize>()? == generations && mask == "0xf",
                        "invalid fenced network retirement"
                    );
                }
                if let Some(Record::Exit(exit)) = serial::read_record(&line)? {
                    if let Some(elapsed) = network::decode_sample(exit.status) {
                        ensure!(fenced.is_none(), "duplicate fenced network sample");
                        fenced = Some(elapsed);
                        continue;
                    }
                    if exit.status == network::DRIVER_AGREED {
                        ensure!(!replacement, "duplicate VirtIO reconnect verdict");
                        replacement = true;
                    } else if exit.status == LOADER_AGREED {
                        let baseline = baseline.context("missing kernel network sample")?;
                        let fenced = fenced.context("missing fenced network sample")?;
                        ensure!(
                            replacement && generations == network::ROUNDS,
                            "missing fenced reconnect"
                        );
                        return Ok((baseline, fenced));
                    } else {
                        bail!("unexpected VirtIO benchmark exit {:#x}", exit.status);
                    }
                }
            }
            Event::Exited(status) => bail!("QEMU exited before the network comparison ({status})"),
            Event::TimedOut => bail!("timed out waiting for the network comparison"),
        }
    }
}
