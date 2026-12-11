use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use fscommon::{BufStream, StreamSlice};
use native_abi::witness::block_write;

use crate::image::corpus;
use crate::paths::RunDirectory;

// The kernel reads the block size from Identify, and QEMU's raw format is 512-byte blocks.
const BLOCK_BYTES: u64 = 512;
const SIGNED_BLOCKS: u64 = 8;
// The FAT32 volume starts where a partition table would put it, so the reader takes a base.
const VOLUME_SECTOR: u64 = 2048;
pub(crate) const NAMESPACE_BYTES: u64 = VOLUME_SECTOR * BLOCK_BYTES + corpus::VOLUME_BYTES as u64;
pub(super) const SCRATCH_IMAGE_NAME: &str = "block-scratch.img";

pub(super) fn create_scratch(run: &RunDirectory) -> Result<()> {
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(run.path().join(SCRATCH_IMAGE_NAME))?
        .set_len(block_write::DISK_SECTORS * BLOCK_BYTES)?;
    Ok(())
}

pub(super) fn verify_scratch(run: &RunDirectory, committed: u16) -> Result<()> {
    let mut image = File::open(run.path().join(SCRATCH_IMAGE_NAME))?;
    image.seek(SeekFrom::Start(block_write::FIRST_SECTOR * BLOCK_BYTES))?;
    let mut sector = [0; BLOCK_BYTES as usize];
    for slot in 1..=block_write::DISK_BATCHES {
        let batch = committed
            .checked_sub(slot)
            .map(|past| slot + past / block_write::DISK_BATCHES * block_write::DISK_BATCHES);
        for member in 0..block_write::BATCH {
            image.read_exact(&mut sector)?;
            let expected = batch.map_or([0; BLOCK_BYTES as usize], |batch| {
                block_write::payload(batch, member)
            });
            ensure!(
                sector == expected,
                "VirtIO scratch sector {} differs from its final acknowledged contents",
                block_write::sector(slot, member)
            );
        }
    }
    Ok(())
}

// Distinct in every block, so a driver that skipped the read or ignored the address fails.
const fn signature(lba: u64) -> u64 {
    0x5749_5A44_0000_0000 | lba
}

pub(crate) fn write_namespace(path: &Path) -> Result<()> {
    let written = (|| -> Result<()> {
        let mut file = crate::paths::create_read_write(path)?;
        file.set_len(NAMESPACE_BYTES)?;
        for lba in 0..SIGNED_BLOCKS {
            file.seek(SeekFrom::Start(lba * BLOCK_BYTES))?;
            file.write_all(&signature(lba).to_le_bytes())?;
        }
        let volume = StreamSlice::new(&mut file, VOLUME_SECTOR * BLOCK_BYTES, NAMESPACE_BYTES)?;
        corpus::populate(BufStream::new(volume))?;
        Ok(())
    })();
    written.with_context(|| format!("writing the NVMe namespace {}", path.display()))
}
