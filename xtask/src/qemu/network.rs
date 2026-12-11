use core::time::Duration;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use boot_record::Record;
use native_abi::witness::{LOADER_AGREED, network};

use super::{BlockFixture, Control, Event, Installation, Machine, Processors, Remapping, serial};
use crate::paths::RunDirectory;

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
                        network::SUPERVISOR_AGREED => supervisor = true,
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
