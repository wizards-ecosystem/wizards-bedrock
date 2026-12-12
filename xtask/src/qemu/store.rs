use core::time::Duration;
use std::fs;
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use image_store::{BLOCK_BYTES, Block, Error, Medium, Store};
use nvme::{STORE_SCRATCH_BYTES, StorePartition, StoreStep};

use super::{BlockFixture, Control, Event, Installation, Machine, Processors, Remapping, serial};
use crate::paths::{NVME_IMAGE_NAME, RunDirectory};

const EDGE: usize = 1024 * 1024;
const SIZE: usize = STORE_SCRATCH_BYTES as usize;

pub(crate) fn exercise(run: &RunDirectory) -> Result<()> {
    let mut installation = Installation::locate()?;
    let loader = crate::image::read_loader(&run.image())?;
    ensure!(loader.len() > BLOCK_BYTES, "need a multi-block boot module");
    for bytes in [512, 4096] {
        installation.native_4k = bytes == 4096;
        let path = run.path().join(NVME_IMAGE_NAME);
        let mut disk = vec![0_u8; SIZE];
        disk[..EDGE].fill(0x5a);
        disk[SIZE - EDGE..].fill(0xa5);
        let label = StorePartition::mbr(bytes).context("unsupported NVMe geometry")?;
        disk[..512].copy_from_slice(&label);
        if bytes == 512 {
            disk[458] ^= 1;
            fs::write(&path, &disk)?;
            check_boot(
                run,
                &installation,
                StoreStep::Publish,
                Some("Admission(Unprovisioned)"),
            )?;
            ensure!(fs::read(&path)? == disk, "refused namespace was modified");
            disk[..512].copy_from_slice(&label);
        }
        fs::write(&path, &disk)?;
        for step in [StoreStep::Publish, StoreStep::Reassign, StoreStep::Reopen] {
            check_boot(run, &installation, step, None)?;
            let result = fs::read(&path)?;
            ensure!(
                result.len() == SIZE
                    && result[..EDGE] == disk[..EDGE]
                    && result[SIZE - EDGE..] == disk[SIZE - EDGE..],
                "write escaped the provisioned partition"
            );
            ensure!(
                (result == disk) == (step == StoreStep::Reopen),
                "unexpected disk change at {step:?}"
            );
            verify_contents(&result[EDGE..SIZE - EDGE], step, &loader)?;
            if step == StoreStep::Publish {
                let mut corrupt = result.clone();
                let sector = corrupt[EDGE..SIZE - EDGE]
                    .chunks_exact_mut(BLOCK_BYTES)
                    .find(|page| *page == &loader[..BLOCK_BYTES])
                    .context("missing first loader block")?;
                sector[0] ^= 1;
                fs::write(&path, &corrupt)?;
                check_boot(
                    run,
                    &installation,
                    StoreStep::Reassign,
                    Some("Store(Corrupt)"),
                )?;
                ensure!(
                    fs::read(&path)? == corrupt,
                    "a refused image changed the store"
                );
                corrupt.copy_from_slice(&result);
                corrupt[EDGE..EDGE + BLOCK_BYTES].fill(0);
                corrupt[EDGE + BLOCK_BYTES + 32] ^= 1;
                fs::write(&path, &corrupt)?;
                check_boot(
                    run,
                    &installation,
                    StoreStep::Publish,
                    Some("Store(Corrupt)"),
                )?;
                ensure!(
                    fs::read(&path)? == corrupt,
                    "a damaged root was reclaimed as a blank store"
                );
                fs::write(&path, &result)?;
            }
            disk = result;
            println!("[xtask] verified NVMe {bytes}-byte blocks after {step:?}");
        }
    }
    Ok(())
}

fn check_boot(
    run: &RunDirectory,
    installation: &Installation,
    step: StoreStep,
    refusal: Option<&str>,
) -> Result<()> {
    let phase = match step {
        StoreStep::Publish => 1,
        StoreStep::Reassign => 2,
        StoreStep::Reopen => 3,
    };
    let command = installation.command(
        run,
        Remapping::Present,
        Processors::Four,
        BlockFixture::Store(phase),
    )?;
    let mut machine = Machine::launch(command, Control::None)?;
    let deadline = Instant::now() + Duration::from_secs(60);
    let mut from_store = false;
    let refused = format!("[warn ] nvme-store: {step:?} refused:");
    let bytes = if installation.native_4k { 4096 } else { 512 };
    let clean =
        format!("[info ] nvme-store: {step:?} complete on {bytes}-byte blocks, clean shutdown");
    let mut stopped = false;
    loop {
        match machine.next(deadline)? {
            Event::Line(line) => {
                serial::require_no_panic(&line, "NVMe image store")?;
                stopped |= line == clean;
                from_store |= line == "[info ] nvme-store: starting the verified loader from NVMe";
                if line.starts_with(&refused) {
                    ensure!(
                        refusal.is_some_and(|error| line == format!("{refused} {error}"))
                            && !stopped,
                        "unexpected storage failure: {line}"
                    );
                    return Ok(());
                }
                if line == "[info ] user: ring 3 call observed" {
                    ensure!(
                        refusal.is_none() && stopped && from_store == (step != StoreStep::Reopen),
                        "ring 3 booted without its expected verified image"
                    );
                    return Ok(());
                }
                ensure!(
                    !line.contains("fact name=settled") || stopped && refusal.is_none(),
                    "missing NVMe handoff"
                );
            }
            Event::Exited(status) => bail!("QEMU exited during the store check ({status})"),
            Event::TimedOut => bail!("NVMe storage timed out at {step:?}"),
        }
    }
}

// Count the raw payloads independently of the store's index and deduplication statistics.
fn verify_contents(partition: &[u8], step: StoreStep, loader: &[u8]) -> Result<()> {
    let old = [0x42; 32];
    let new = [0x24; 32];
    let (owner, rejected) = if step == StoreStep::Publish {
        (old, new)
    } else {
        (new, old)
    };
    let mut disk = Snapshot(partition);
    ensure!(
        matches!(Store::open(&mut disk, rejected), Err(Error::WrongOwner)),
        "unexpected owner"
    );
    let mut store = Store::open(&mut disk, owner)?;
    let mut expected = loader.to_vec();
    for version in 0..3 {
        if version == 1 {
            *expected.last_mut().context("empty loader")? ^= 0xa5;
        } else if version == 2 {
            expected.fill(0);
        }
        let digest = crate::sha256::digest(&expected);
        if (version == 2) == (step == StoreStep::Publish) {
            ensure!(
                matches!(store.len(digest), Err(Error::NotFound)),
                "digest visible across owners"
            );
            continue;
        }
        let mut restored = vec![0xcc; expected.len() + 1];
        ensure!(
            store.len(digest)? == expected.len() as u64
                && store.read(digest, 0, &mut restored)? == expected.len()
                && restored[..expected.len()] == expected
                && restored[expected.len()] == 0xcc,
            "failed to restore published image at {step:?}"
        );
        if step == StoreStep::Publish {
            for bytes in expected.chunks(BLOCK_BYTES) {
                let mut page = [0; BLOCK_BYTES];
                page[..bytes.len()].copy_from_slice(bytes);
                if page != [0; BLOCK_BYTES] {
                    let copies = partition
                        .chunks_exact(BLOCK_BYTES)
                        .filter(|chunk| *chunk == page)
                        .count();
                    ensure!(
                        copies == 1,
                        "expected one physical copy of an image chunk, got {copies}"
                    );
                }
            }
        }
    }
    Ok(())
}

struct Snapshot<'a>(&'a [u8]);

impl Medium for Snapshot<'_> {
    fn blocks(&self) -> u64 {
        (self.0.len() / BLOCK_BYTES) as u64
    }

    fn read(&mut self, block: u64, into: &mut Block) -> Result<(), Error> {
        if block >= self.blocks() {
            return Err(Error::Bounds);
        }
        let start = block as usize * BLOCK_BYTES;
        into.copy_from_slice(&self.0[start..start + BLOCK_BYTES]);
        Ok(())
    }

    fn write(&mut self, _: u64, _: &Block) -> Result<(), Error> {
        Err(Error::Io)
    }

    fn flush(&mut self) -> Result<(), Error> {
        Ok(())
    }
}
