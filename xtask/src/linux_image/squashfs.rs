use std::collections::BTreeMap;

use anyhow::{Context, Result};

use super::tree::{Node, Tree};

const MAGIC: &[u8; 4] = b"hsqs";
const SUPERBLOCK_BYTES: usize = 96;
const BLOCK_LOG: u16 = 17;
const BLOCK_BYTES: usize = 1 << BLOCK_LOG;
const METADATA_BYTES: usize = 8192;
const METADATA_HEADER: usize = 2;
const STORED_METADATA: u16 = 0x8000;
const STORED_BLOCK: u32 = 1 << 24;
const NONE: u32 = u32::MAX;
const NO_TABLE: u64 = u64::MAX;
const ZLIB: u16 = 1;
const VERSION: [u16; 2] = [4, 0];
const DEVICE_BYTES: usize = 4096;
const LISTING_ENTRIES: usize = 256;
// The driver counts the "." and ".." it synthesises as three bytes.
const LISTING_BIAS: usize = 3;

mod flag {
    pub(super) const STORED_INODES: u16 = 1;
    pub(super) const STORED_DATA: u16 = 1 << 1;
    pub(super) const STORED_FRAGMENTS: u16 = 1 << 3;
    pub(super) const NO_FRAGMENTS: u16 = 1 << 4;
    pub(super) const NO_ATTRIBUTES: u16 = 1 << 9;
    pub(super) const STORED_IDS: u16 = 1 << 11;
}

mod kind {
    pub(super) const DIRECTORY: u16 = 1;
    pub(super) const FILE: u16 = 2;
    pub(super) const SYMLINK: u16 = 3;
}

#[derive(Clone, Copy, Debug)]
struct Position {
    block: u32,
    offset: u16,
}

#[derive(Debug, Default)]
struct Metadata(Vec<u8>);

impl Metadata {
    fn position(&self) -> Result<Position> {
        let block = self.0.len() / METADATA_BYTES * (METADATA_HEADER + METADATA_BYTES);
        Ok(Position {
            block: u32::try_from(block)?,
            offset: u16::try_from(self.0.len() % METADATA_BYTES)?,
        })
    }

    fn u16(&mut self, value: u16) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn u32(&mut self, value: u32) {
        self.0.extend_from_slice(&value.to_le_bytes());
    }

    fn write_to(&self, out: &mut Vec<u8>) -> Result<u64> {
        let start = out.len() as u64;
        for block in self.0.chunks(METADATA_BYTES) {
            let header = STORED_METADATA | u16::try_from(block.len())?;
            out.extend_from_slice(&header.to_le_bytes());
            out.extend_from_slice(block);
        }
        Ok(start)
    }
}

#[derive(Debug)]
struct Child<'a> {
    name: &'a str,
    number: u32,
    kind: u16,
    inode: Position,
}

pub(crate) fn write(tree: &Tree) -> Result<Vec<u8>> {
    let entries = tree.entries();
    let numbers: BTreeMap<&str, u32> = (1..).zip(entries.keys()).map(|(n, p)| (&**p, n)).collect();
    let count = u32::try_from(entries.len())?;
    let mut ids: Vec<u32> = entries.values().flat_map(|e| [e.uid, e.gid]).collect();
    ids.sort_unstable();
    ids.dedup();
    let id_index = |id: u32| -> Result<u16> {
        let index = ids.binary_search(&id).ok().context("unlisted owner")?;
        Ok(u16::try_from(index)?)
    };

    let mut out = vec![0; SUPERBLOCK_BYTES];
    let mut inodes = Metadata::default();
    let mut listings = Metadata::default();
    let mut children: BTreeMap<&str, Vec<Child<'_>>> = BTreeMap::new();
    let mut root = None;
    // Reversed, every child's inode is placed before its parent lists it.
    for (path, entry) in entries.iter().rev() {
        let number = numbers[path.as_str()];
        let parent = path.rsplit_once('/').map_or("", |(parent, _)| parent);
        let kind = match entry.node {
            Node::Directory => kind::DIRECTORY,
            Node::File(_) => kind::FILE,
            Node::Symlink(_) => kind::SYMLINK,
        };
        let mut listed = children.remove(path.as_str()).unwrap_or_default();
        listed.reverse();
        let listing = listings.position()?;
        let before = listings.0.len();
        write_listing(&mut listings, &listed)?;
        let listing_bytes = listings.0.len() - before + LISTING_BIAS;

        let inode = inodes.position()?;
        inodes.u16(kind);
        inodes.u16(entry.mode);
        inodes.u16(id_index(entry.uid)?);
        inodes.u16(id_index(entry.gid)?);
        inodes.u32(0);
        inodes.u32(number);
        match &entry.node {
            Node::Directory => {
                let nested = listed.iter().filter(|c| c.kind == kind::DIRECTORY).count();
                inodes.u32(listing.block);
                inodes.u32(u32::try_from(2 + nested)?);
                inodes.u16(
                    u16::try_from(listing_bytes)
                        .with_context(|| format!("/{path} lists too many names"))?,
                );
                inodes.u16(listing.offset);
                inodes.u32(if path.is_empty() {
                    count + 1
                } else {
                    numbers[parent]
                });
            }
            Node::File(bytes) => {
                inodes.u32(u32::try_from(out.len())?);
                inodes.u32(NONE);
                inodes.u32(0);
                inodes.u32(u32::try_from(bytes.len())?);
                for block in bytes.chunks(BLOCK_BYTES) {
                    inodes.u32(STORED_BLOCK | u32::try_from(block.len())?);
                }
                out.extend_from_slice(bytes);
            }
            Node::Symlink(target) => {
                inodes.u32(1);
                inodes.u32(u32::try_from(target.len())?);
                inodes.0.extend_from_slice(target.as_bytes());
            }
        }
        if path.is_empty() {
            root = Some(inode);
        } else {
            children.entry(parent).or_default().push(Child {
                name: path.rsplit('/').next().unwrap_or(path),
                number,
                kind,
                inode,
            });
        }
    }
    let root = root.context("the tree has no root")?;

    let inode_table = inodes.write_to(&mut out)?;
    let listing_table = listings.write_to(&mut out)?;
    let mut owners = Metadata::default();
    ids.iter().for_each(|&id| owners.u32(id));
    let owner_block = owners.write_to(&mut out)?;
    let owner_table = out.len() as u64;
    out.extend_from_slice(&owner_block.to_le_bytes());
    let used = out.len() as u64;

    let mut superblock = Vec::with_capacity(SUPERBLOCK_BYTES);
    superblock.extend_from_slice(MAGIC);
    for word in [count, 0, u32::try_from(BLOCK_BYTES)?, 0] {
        superblock.extend_from_slice(&word.to_le_bytes());
    }
    let flags = flag::STORED_INODES
        | flag::STORED_DATA
        | flag::STORED_FRAGMENTS
        | flag::NO_FRAGMENTS
        | flag::NO_ATTRIBUTES
        | flag::STORED_IDS;
    let [major, minor] = VERSION;
    let id_count = u16::try_from(ids.len())?;
    for half in [ZLIB, BLOCK_LOG, flags, id_count, major, minor] {
        superblock.extend_from_slice(&half.to_le_bytes());
    }
    for long in [
        u64::from(root.block) << 16 | u64::from(root.offset),
        used,
        owner_table,
        NO_TABLE,
        inode_table,
        listing_table,
        owner_block,
        NO_TABLE,
    ] {
        superblock.extend_from_slice(&long.to_le_bytes());
    }
    out[..SUPERBLOCK_BYTES].copy_from_slice(&superblock);
    out.resize(out.len().next_multiple_of(DEVICE_BYTES), 0);
    Ok(out)
}

fn write_listing(listings: &mut Metadata, children: &[Child<'_>]) -> Result<()> {
    for run in children.chunk_by(|a, b| a.inode.block == b.inode.block) {
        for group in run.chunks(LISTING_ENTRIES) {
            let first = &group[0];
            listings.u32(u32::try_from(group.len() - 1)?);
            listings.u32(first.inode.block);
            listings.u32(first.number);
            for child in group {
                let delta = i64::from(child.number) - i64::from(first.number);
                listings.u16(child.inode.offset);
                listings
                    .0
                    .extend_from_slice(&i16::try_from(delta)?.to_le_bytes());
                listings.u16(child.kind);
                listings.u16(u16::try_from(child.name.len() - 1)?);
                listings.0.extend_from_slice(child.name.as_bytes());
            }
        }
    }
    Ok(())
}
