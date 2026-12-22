use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use fscommon::{BufStream, StreamSlice};
use native_abi::witness::block_write;

use crate::image::{corpus, media};
use crate::paths::RunDirectory;

// The FAT and VirtIO fixtures are sector addressed for either native NVMe block size.
const BLOCK_BYTES: u64 = 512;
// The FAT32 volume starts where a partition table would put it, so the reader takes a base.
const VOLUME_SECTOR: u64 = 2048;
pub(crate) const NAMESPACE_BYTES: u64 = VOLUME_SECTOR * BLOCK_BYTES + corpus::VOLUME_BYTES as u64;
pub(crate) const MEDIA_NAMESPACE_BYTES: u64 = VOLUME_SECTOR * BLOCK_BYTES + media::VOLUME_BYTES;
pub(super) const SCRATCH_IMAGE_NAME: &str = "block-scratch.img";

type Seed = [u8; 32];

pub(super) fn create_scratch(run: &RunDirectory) -> Result<Seed> {
    let mut image = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(run.path().join(SCRATCH_IMAGE_NAME))?;
    image.set_len(block_write::DISK_SECTORS * BLOCK_BYTES)?;
    // Only the provisioner retains the initial state after the first two publications.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)?;
    let seed = crate::sha256::digest(&now.as_nanos().to_le_bytes());
    let mut page = [[0; BLOCK_BYTES as usize]; native_abi::PAGE_BYTES / BLOCK_BYTES as usize];
    let offset = 2 + block_write::BATCH * (8 + block_write::SECTOR_BYTES);
    page.as_flattened_mut()[offset..offset + seed.len()].copy_from_slice(&seed);
    checkpoint::publish(&mut Snapshot(&mut image), None, &page)?;
    Ok(seed)
}

pub(super) fn pause_replacement(run: &RunDirectory, pause: bool) -> Result<()> {
    let mut image = OpenOptions::new()
        .read(true)
        .write(true)
        .open(run.path().join(SCRATCH_IMAGE_NAME))?;
    let control = SeekFrom::Start(block_write::CONTROL_SECTOR * BLOCK_BYTES);
    let zero = [0; block_write::SECTOR_BYTES];
    let marker = block_write::PAUSE_REPLACEMENT;
    let (expected, next) = if pause {
        (zero, marker)
    } else {
        (marker, zero)
    };
    let mut found = zero;
    image.seek(control)?;
    image.read_exact(&mut found)?;
    ensure!(found == expected, "unexpected scratch control sector");
    image.seek(control)?;
    image.write_all(&next)?;
    image.sync_all()?;
    Ok(())
}

struct Snapshot<'a>(&'a mut File);

impl checkpoint::Medium for Snapshot<'_> {
    fn read(&mut self, sector: u8) -> Result<checkpoint::Sector, checkpoint::Error> {
        let mut bytes = [0; BLOCK_BYTES as usize];
        self.0
            .seek(SeekFrom::Start(u64::from(sector) * BLOCK_BYTES))
            .and_then(|_| self.0.read_exact(&mut bytes))
            .map_err(|_| checkpoint::Error::Io)?;
        Ok(bytes)
    }

    fn write(&mut self, sector: u8, data: &checkpoint::Sector) -> Result<(), checkpoint::Error> {
        self.0
            .seek(SeekFrom::Start(u64::from(sector) * BLOCK_BYTES))
            .and_then(|_| self.0.write_all(data))
            .map_err(|_| checkpoint::Error::Io)
    }

    fn flush(&mut self) -> Result<(), checkpoint::Error> {
        self.0.sync_all().map_err(|_| checkpoint::Error::Io)
    }
}

fn verify_snapshot(image: &mut File, batch: u16, revision: u64, seed: Seed) -> Result<()> {
    let mut page = [[0; BLOCK_BYTES as usize]; native_abi::PAGE_BYTES / BLOCK_BYTES as usize];
    let (head, count) = checkpoint::restore(&mut Snapshot(image), &mut page)?
        .context("missing journal checkpoint")?;
    ensure!(
        head.revision == revision && count == page.len(),
        "unexpected checkpoint {head:?}, {count} chunks"
    );
    let mut expected = [0; native_abi::PAGE_BYTES];
    expected[..2].copy_from_slice(&batch.to_le_bytes());
    let mut offset = 2;
    for member in 0..block_write::BATCH {
        let address = block_write::sector(batch, member).to_le_bytes();
        let bytes = block_write::payload(batch, member);
        expected[offset..offset + address.len()].copy_from_slice(&address);
        offset += address.len();
        expected[offset..offset + bytes.len()].copy_from_slice(&bytes);
        offset += bytes.len();
    }
    let mut state = seed;
    for seq in 1..=batch {
        let mut transition = bedrock_sha256::Hasher::new();
        transition.update(&state)?;
        transition.update(&seq.to_le_bytes())?;
        state = transition.finish();
    }
    expected[offset..offset + state.len()].copy_from_slice(&state);
    ensure!(
        page.as_flattened() == expected,
        "wrong journal checkpoint for batch {batch}"
    );
    println!(
        "[xtask] restored journal revision {revision} for batch {batch}, SHA-256 {}",
        crate::sha256::hex(&head.content)
    );
    Ok(())
}

pub(super) fn interrupted_head(run: &RunDirectory, checkpoint: u16, seed: Seed) -> Result<u16> {
    let mut image = OpenOptions::new()
        .read(true)
        .write(true)
        .open(run.path().join(SCRATCH_IMAGE_NAME))?;
    verify_snapshot(&mut image, checkpoint, 3, seed)?;
    image.seek(SeekFrom::Start(
        block_write::FIRST_RECEIPT_SECTOR * BLOCK_BYTES,
    ))?;
    let mut sector = [0; BLOCK_BYTES as usize];
    let mut last = 0;
    for lba in block_write::FIRST_RECEIPT_SECTOR..block_write::FIRST_SECTOR {
        image.read_exact(&mut sector)?;
        if let Some(batch) = block_write::decode_receipt(lba, &sector) {
            last = last.max(batch);
        }
    }
    ensure!(
        last > checkpoint,
        "interrupted guest did not commit a receipt beyond the checkpoint"
    );
    image.seek(SeekFrom::Start(block_write::sector(last, 0) * BLOCK_BYTES))?;
    for member in 0..block_write::BATCH {
        image.read_exact(&mut sector)?;
        ensure!(
            sector == block_write::payload(last, member),
            "incomplete batch {last} after VM kill"
        );
    }
    Ok(last)
}

pub(super) fn verify_scratch(
    run: &RunDirectory,
    committed: u16,
    revision: u64,
    seed: Seed,
) -> Result<()> {
    let mut image = OpenOptions::new()
        .read(true)
        .write(true)
        .open(run.path().join(SCRATCH_IMAGE_NAME))?;
    let mut sector = [0; BLOCK_BYTES as usize];
    verify_snapshot(&mut image, committed, revision, seed)?;
    let mut extent = [0; checkpoint::SECTORS * BLOCK_BYTES as usize];
    image.rewind()?;
    image.read_exact(&mut extent)?;
    ensure!(
        !extent.windows(seed.len()).any(|part| part == seed),
        "initial state survived recycling"
    );
    let start = checkpoint::SECTORS as u64;
    image.seek(SeekFrom::Start(start * BLOCK_BYTES))?;
    for lba in start..block_write::FIRST_RECEIPT_SECTOR {
        image.read_exact(&mut sector)?;
        ensure!(
            sector == [0; BLOCK_BYTES as usize],
            "unexpected write to scratch sector {lba}"
        );
    }
    for lba in block_write::FIRST_RECEIPT_SECTOR..block_write::FIRST_SECTOR {
        image.read_exact(&mut sector)?;
        let batch = if lba == block_write::receipt_sector(committed) {
            committed
        } else {
            committed
                .checked_sub(1)
                .context("missing previous scratch batch")?
        };
        ensure!(
            block_write::decode_receipt(lba, &sector) == Some(batch),
            "scratch receipt at sector {lba} does not validate for batch {batch}"
        );
    }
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
    write_volume(path, NAMESPACE_BYTES, |volume| corpus::populate(volume))
}

pub(crate) fn write_media_namespace(path: &Path, media: &[u8]) -> Result<()> {
    write_volume(path, MEDIA_NAMESPACE_BYTES, |volume| {
        media::populate(volume, media)
    })
}

pub(crate) fn read_media_namespace(path: &Path) -> Result<Vec<u8>> {
    let volume = File::open(path)
        .map_err(anyhow::Error::from)
        .and_then(|file| {
            let start = VOLUME_SECTOR * BLOCK_BYTES;
            Ok(StreamSlice::new(file, start, MEDIA_NAMESPACE_BYTES)?)
        });
    volume
        .and_then(|volume| media::read(BufStream::new(volume)))
        .with_context(|| format!("reading the NVMe namespace {}", path.display()))
}

fn write_volume(
    path: &Path,
    bytes: u64,
    populate: impl FnOnce(BufStream<StreamSlice<&mut File>>) -> Result<()>,
) -> Result<()> {
    let written = (|| -> Result<()> {
        let mut file = crate::paths::create_read_write(path)?;
        file.set_len(bytes)?;
        for lba in 0..VOLUME_SECTOR {
            file.seek(SeekFrom::Start(lba * BLOCK_BYTES))?;
            file.write_all(&signature(lba).to_le_bytes())?;
        }
        let volume = StreamSlice::new(&mut file, VOLUME_SECTOR * BLOCK_BYTES, bytes)?;
        populate(BufStream::new(volume))
    })();
    written.with_context(|| format!("writing the NVMe namespace {}", path.display()))
}

pub(super) fn write_nvme_bench_namespace(path: &Path, native_4k: bool) -> Result<()> {
    const START: u64 = 124;
    const END: u64 = 256;
    let bytes = if native_4k { 4096 } else { BLOCK_BYTES };
    write_namespace(path)?;
    let mut file = OpenOptions::new().write(true).open(path)?;
    file.seek(SeekFrom::Start(START * bytes))?;
    let mut block = [0; 4096];
    let block = &mut block[..bytes as usize];
    for lba in START..END {
        block[0] = lba as u8;
        block[bytes as usize - 1] = lba as u8;
        file.write_all(block)?;
    }
    Ok(())
}
