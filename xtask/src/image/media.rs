use std::io::{Read, Seek, Write};

use anyhow::{Context, Result};
use fatfs::{FatType, FileSystem, FormatVolumeOptions, FsOptions};
use native_abi::witness::boxes::MEDIA_FILE;

use super::esp;
use crate::paths;

// The kernel walks the file's cluster chain again for every 512 bytes it reads, so clusters are as
// large as FAT32 allows, and it needs at least 65,525 of them.
const CLUSTER_BYTES: u32 = 64 * 1024;
pub(crate) const VOLUME_BYTES: u64 = 65_600 * CLUSTER_BYTES as u64;

pub(crate) fn populate(mut volume: impl Read + Write + Seek, media: &[u8]) -> Result<()> {
    let options = FormatVolumeOptions::new()
        .fat_type(FatType::Fat32)
        .bytes_per_cluster(CLUSTER_BYTES)
        .volume_label(paths::ESP_LABEL);
    fatfs::format_volume(&mut volume, options).context("formatting the media volume")?;
    let filesystem =
        FileSystem::new(volume, FsOptions::new()).context("opening the media volume")?;
    esp::write_file(&filesystem.root_dir(), MEDIA_FILE, media)?;
    filesystem.unmount().context("unmounting the media volume")
}

pub(crate) fn read(volume: impl Read + Write + Seek) -> Result<Vec<u8>> {
    let filesystem =
        FileSystem::new(volume, FsOptions::new()).context("opening the media volume")?;
    let mut media = Vec::new();
    filesystem
        .root_dir()
        .open_file(MEDIA_FILE)
        .and_then(|mut file| file.read_to_end(&mut media))
        .with_context(|| format!("reading {MEDIA_FILE}"))?;
    Ok(media)
}
