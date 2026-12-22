use std::collections::BTreeMap;

use anyhow::{Context, Result, bail, ensure};
use miniz_oxide::inflate::decompress_to_vec;

use super::tree::{Entry, Node, Tree};

const TAR_BLOCK: usize = 512;
const CPIO_HEADER: usize = 110;
const CPIO_MAGIC: &str = "070701";
const CPIO_TRAILER: &str = "TRAILER!!!";
const CPIO_ALIGNMENT: usize = 4;

pub(crate) fn gunzip(bytes: &[u8]) -> Result<Vec<u8>> {
    const HEADER: usize = 10;
    const TRAILER: usize = 8;
    const NAMED: u8 = 1 << 3;
    ensure!(
        bytes.starts_with(&[0x1f, 0x8b, 8]) && bytes.len() > HEADER + TRAILER,
        "not a gzip member"
    );
    let mut body = &bytes[HEADER..bytes.len() - TRAILER];
    match bytes[3] {
        0 => {}
        NAMED => {
            let name = body.iter().position(|&byte| byte == 0);
            body = &body[name.context("an endless gzip name")? + 1..];
        }
        other => bail!("unsupported gzip flags {other:#x}"),
    }
    let output = decompress_to_vec(body)
        .map_err(|error| anyhow::anyhow!("inflating a gzip member: {error}"))?;
    let declared = u32::from_le_bytes(bytes[bytes.len() - 4..].try_into()?);
    ensure!(
        output.len() == usize::try_from(declared)?,
        "the gzip member does not have its declared length"
    );
    Ok(output)
}

fn slice(bytes: &[u8], at: usize, length: usize) -> Result<&[u8]> {
    at.checked_add(length)
        .and_then(|end| bytes.get(at..end))
        .context("the archive is truncated")
}

fn number(field: &[u8], radix: u32) -> Result<u32> {
    const BINARY: u8 = 1 << 7;
    if let [first, digits @ .., a, b, c, d] = field
        && first & BINARY != 0
    {
        ensure!(
            *first == BINARY && digits.iter().all(|&digit| digit == 0),
            "an archive number is too large"
        );
        return Ok(u32::from_be_bytes([*a, *b, *c, *d]));
    }
    let text = core::str::from_utf8(field)?.trim_matches(['\0', ' ']);
    u32::from_str_radix(text, radix).with_context(|| format!("not an archive number: {text:?}"))
}

fn text(field: &[u8]) -> Result<&str> {
    let end = field
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(field.len());
    Ok(core::str::from_utf8(&field[..end])?)
}

pub(crate) fn read_tar(bytes: &[u8]) -> Result<Tree> {
    let mut tree = Tree::new();
    let mut at = 0;
    while let Some(header) = bytes.get(at..at + TAR_BLOCK)
        && header[0] != 0
    {
        let name = text(&header[..100])?;
        ensure!(header[345] == 0, "tar name prefix on {name}");
        let size = usize::try_from(number(&header[124..136], 8)?)?;
        let node = match header[156] {
            b'0' => Node::File(slice(bytes, at + TAR_BLOCK, size)?.to_vec()),
            b'2' => Node::Symlink(text(&header[157..257])?.to_owned()),
            b'5' => Node::Directory,
            other => bail!("unsupported tar entry type {other:#x} on {name}"),
        };
        let entry = Entry {
            mode: u16::try_from(number(&header[100..108], 8)? & 0o7777)?,
            uid: number(&header[108..116], 8)?,
            gid: number(&header[116..124], 8)?,
            node,
        };
        let path = name.trim_start_matches("./").trim_end_matches('/');
        tree.insert(path, entry);
        at += TAR_BLOCK + size.next_multiple_of(TAR_BLOCK);
    }
    Ok(tree)
}

pub(crate) fn write_tar(tree: &Tree) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for (path, entry) in tree.entries().iter().filter(|(path, _)| !path.is_empty()) {
        let (kind, body, link): (u8, &[u8], &str) = match &entry.node {
            Node::File(bytes) => (b'0', bytes, ""),
            Node::Symlink(target) => (b'2', &[], target),
            Node::Directory => (b'5', &[], ""),
        };
        ensure!(
            path.len() <= 100 && link.len() <= 100,
            "tar name too long: {path}"
        );
        let mut header = [0; TAR_BLOCK];
        let mut put = |at: usize, value: &[u8]| header[at..at + value.len()].copy_from_slice(value);
        put(0, path.as_bytes());
        put(100, format!("{:07o}", entry.mode).as_bytes());
        put(108, format!("{:07o}", entry.uid).as_bytes());
        put(116, format!("{:07o}", entry.gid).as_bytes());
        put(124, format!("{:011o}", body.len()).as_bytes());
        put(136, b"00000000000");
        put(148, b"        ");
        put(156, &[kind]);
        put(157, link.as_bytes());
        put(257, b"ustar\x0000");
        let checksum: u32 = header.iter().map(|&byte| u32::from(byte)).sum();
        header[148..156].copy_from_slice(format!("{checksum:06o}\0 ").as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(body);
        out.resize(out.len().next_multiple_of(TAR_BLOCK), 0);
    }
    out.resize(out.len() + 2 * TAR_BLOCK, 0);
    Ok(out)
}

pub(crate) fn read_cpio_files(bytes: &[u8]) -> Result<BTreeMap<&str, &[u8]>> {
    let mut files = BTreeMap::new();
    let mut at = 0;
    loop {
        let header = slice(bytes, at, CPIO_HEADER)?;
        ensure!(
            header.starts_with(CPIO_MAGIC.as_bytes()),
            "not a newc cpio header"
        );
        let field = |index: usize| -> Result<usize> {
            let start = CPIO_MAGIC.len() + index * 8;
            Ok(usize::try_from(number(&header[start..start + 8], 16)?)?)
        };
        let (mode, size, name_size) = (field(1)?, field(6)?, field(11)?);
        let name = text(slice(bytes, at + CPIO_HEADER, name_size)?)?;
        if name == CPIO_TRAILER {
            return Ok(files);
        }
        let body = (at + CPIO_HEADER + name_size).next_multiple_of(CPIO_ALIGNMENT);
        if mode & 0o170_000 == 0o100_000 {
            files.insert(name, slice(bytes, body, size)?);
        }
        at = (body + size).next_multiple_of(CPIO_ALIGNMENT);
    }
}

pub(crate) fn write_cpio(tree: &Tree) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut push = |inode: usize, mode: u32, owner: [u32; 2], name: &str, body: &[u8]| {
        let [uid, gid] = owner;
        let links = 1;
        let size = u32::try_from(body.len())?;
        let name_size = name.len() + 1;
        out.extend_from_slice(
            format!(
                "{CPIO_MAGIC}{inode:08x}{mode:08x}{uid:08x}{gid:08x}{links:08x}{:08x}{size:08x}\
                 {:032x}{name_size:08x}{:08x}{name}\0",
                0, 0, 0
            )
            .as_bytes(),
        );
        out.resize(out.len().next_multiple_of(CPIO_ALIGNMENT), 0);
        out.extend_from_slice(body);
        out.resize(out.len().next_multiple_of(CPIO_ALIGNMENT), 0);
        anyhow::Ok(())
    };
    let named = tree.entries().iter().filter(|(path, _)| !path.is_empty());
    for (index, (path, entry)) in named.enumerate() {
        let body = match &entry.node {
            Node::File(bytes) => bytes.as_slice(),
            Node::Symlink(target) => target.as_bytes(),
            Node::Directory => &[],
        };
        let owner = [entry.uid, entry.gid];
        push(index + 1, entry.unix_mode(), owner, path, body)?;
    }
    push(0, 0, [0, 0], CPIO_TRAILER, &[])?;
    Ok(out)
}
