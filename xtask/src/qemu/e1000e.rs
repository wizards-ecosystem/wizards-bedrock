use core::time::Duration;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use boot_record::Record;
use native_abi::witness::{LOADER_AGREED, e1000e, network};

use super::{
    BlockFixture, Control, Event, Installation, Machine, Nic, Processors, Remapping, serial,
};
use crate::paths::RunDirectory;

const DEADLINE: Duration = Duration::from_secs(30);
const BATCHES: usize = e1000e::TOTAL_BATCHES;
const BOOTS: usize = 15;

pub(crate) fn exercise(run: &RunDirectory) -> Result<()> {
    let mut ratios = [[0.0; e1000e::GENERATIONS]; BOOTS];
    for boot in &mut ratios {
        *boot = measure(run, false)?;
    }
    let ratios = ratios.as_flattened_mut();
    ratios.sort_by(f64::total_cmp);
    let middle = ratios.len() / 2;
    let median = f64::midpoint(ratios[middle - 1], ratios[middle]);
    println!(
        "[xtask] e1000e median fenced/kernel throughput {median:.3} at batch 32, one queue pair active"
    );
    ensure!(
        (0.9..=1.1).contains(&median),
        "e1000e throughput was outside the ten-percent target"
    );
    Ok(())
}

pub(crate) fn timings(run: &RunDirectory) -> Result<()> {
    measure(run, true).map(drop)
}

fn measure(run: &RunDirectory, timings: bool) -> Result<[f64; e1000e::GENERATIONS]> {
    let listener = TcpListener::bind("127.0.0.1:0").context("binding the e1000e frame peer")?;
    let backend = format!("socket,id=wizardnet,connect={}", listener.local_addr()?);
    let command = Installation::locate()?.command_with_nic(
        run,
        Remapping::Present,
        Processors::Four,
        BlockFixture::ReadOnly,
        &backend,
        Nic::E1000e,
    )?;
    let mut machine = Machine::launch(command, Control::None)?;
    let deadline = Instant::now() + DEADLINE;
    let peer = crate::qmp::wait_for_connection(&listener, &mut machine.child, deadline)
        .context("connecting the e1000e frame peer")?;
    peer.set_read_timeout(Some(DEADLINE))?;
    peer.set_write_timeout(Some(DEADLINE))?;
    peer.set_nodelay(true)?;
    let peer = std::thread::spawn(move || exchange(peer));
    let mut kernel = [None; e1000e::GENERATIONS];
    let mut fenced = [0; e1000e::GENERATIONS];
    let mut timed = 0;
    if timings {
        println!("[xtask] e1000e timing columns are count/mean_ns/max_ns");
    }
    loop {
        match machine.next(deadline)? {
            Event::Line(line) => {
                serial::require_no_panic(&line, "e1000e witness")?;
                if let Some(sample) = line
                    .split_once("e1000e-bench: kernel ")
                    .map(|(_, sample)| sample)
                {
                    let (index, cpu, elapsed) = parse_sample(sample)?;
                    ensure!(
                        kernel[index].is_none()
                            && !kernel.iter().flatten().any(|&(seen, _)| seen == cpu),
                        "duplicate e1000e kernel sample for CPU {cpu}"
                    );
                    kernel[index] = Some((cpu, elapsed));
                }
                if line.contains("e1000e-bench: failed") || line.contains("iommu: fault") {
                    bail!("{line}");
                }
                if let Some((_, sample)) = line.split_once("e1000e-timings: mode=") {
                    println!("[xtask] e1000e timings mode={sample}");
                    timed += 1;
                }
                if let Some(Record::Exit(exit)) = serial::read_record(&line)? {
                    if exit.status == LOADER_AGREED {
                        peer.join()
                            .map_err(|_| anyhow::anyhow!("e1000e peer thread panicked"))??;
                        ensure!(
                            kernel.iter().all(Option::is_some)
                                && fenced.iter().all(|elapsed| *elapsed != 0),
                            "incomplete e1000e comparison"
                        );
                        ensure!(
                            !timings || timed == 2 * e1000e::GENERATIONS,
                            "incomplete e1000e timings"
                        );
                        println!(
                            "[xtask] exchanged {} frames in each direction, four fenced generations and one killed driver",
                            BATCHES * network::BATCH
                        );
                        return compare(kernel, fenced);
                    }
                    if let Some((cpu, elapsed)) = e1000e::decode_sample(exit.status) {
                        ensure!(
                            fenced[cpu] == 0,
                            "duplicate e1000e fenced sample for CPU {cpu}"
                        );
                        fenced[cpu] = elapsed;
                    } else {
                        if peer.is_finished() {
                            peer.join()
                                .map_err(|_| anyhow::anyhow!("e1000e peer thread panicked"))??;
                        }
                        bail!("e1000e witness exited with {:#x}", exit.status);
                    }
                }
            }
            Event::Exited(status) => bail!("QEMU exited before e1000e handoff ({status})"),
            Event::TimedOut => {
                if peer.is_finished() {
                    peer.join()
                        .map_err(|_| anyhow::anyhow!("e1000e peer thread panicked"))??;
                }
                bail!("timed out waiting for the e1000e handoff");
            }
        }
    }
}

fn parse_sample(sample: &str) -> Result<(usize, usize, u64)> {
    let mut fields = sample.split_whitespace();
    let mut field = |name: &str| -> Result<u64> {
        Ok(fields
            .next()
            .and_then(|part| part.strip_prefix(name))
            .context("missing e1000e sample field")?
            .parse()?)
    };
    let sample = field("sample=")? as usize;
    let cpu = field("cpu=")? as usize;
    let queues = field("queues=")?;
    let batch = field("batch=")?;
    let frames = field("frames=")?;
    let elapsed = field("elapsed_ns=")?;
    ensure!(
        sample < e1000e::GENERATIONS
            && queues == 1
            && batch == network::BATCH as u64
            && frames == (network::BATCH * e1000e::MEASURED) as u64
            && elapsed > 0
            && fields.next().is_none(),
        "invalid e1000e kernel sample"
    );
    Ok((sample, cpu, elapsed))
}

fn compare(
    kernel: [Option<(usize, u64)>; e1000e::GENERATIONS],
    fenced: [u64; e1000e::GENERATIONS],
) -> Result<[f64; e1000e::GENERATIONS]> {
    let mut ratios = [0.0; e1000e::GENERATIONS];
    for (index, (kernel, fenced)) in kernel.into_iter().zip(fenced).enumerate() {
        let (cpu, kernel) = kernel.context("missing e1000e kernel sample")?;
        let ratio = kernel as f64 / fenced as f64;
        ratios[index] = ratio;
        println!(
            "[xtask] e1000e CPU {cpu}: kernel {kernel} ns, fenced {fenced} ns, throughput ratio {ratio:.3}"
        );
    }
    Ok(ratios)
}

fn exchange(mut peer: TcpStream) -> Result<()> {
    const LENGTH: [u8; 4] = (network::FRAME_BYTES as u32).to_be_bytes();
    let mut replies = [[0; LENGTH.len() + network::FRAME_BYTES]; network::BATCH];
    for batch in 0..BATCHES {
        for (member, reply) in replies.iter_mut().enumerate() {
            read_frame(&mut peer, batch, member)
                .with_context(|| format!("reading e1000e batch {batch} frame {member}"))?;
            reply[..LENGTH.len()].copy_from_slice(&LENGTH);
            reply[LENGTH.len()..].copy_from_slice(&e1000e::frame(batch, member, true));
        }
        peer.write_all(replies.as_flattened())?;
    }
    Ok(())
}

fn read_frame(peer: &mut TcpStream, batch: usize, member: usize) -> Result<()> {
    let mut frame = [0; 1514];
    loop {
        let mut length = [0; 4];
        peer.read_exact(&mut length)?;
        let frame = frame
            .get_mut(..u32::from_be_bytes(length) as usize)
            .context("oversized e1000e frame")?;
        peer.read_exact(frame)?;
        if network::is_witness_frame(frame) {
            ensure!(
                frame == e1000e::frame(batch, member, false),
                "incorrect e1000e frame {batch}/{member}"
            );
            return Ok(());
        }
    }
}
