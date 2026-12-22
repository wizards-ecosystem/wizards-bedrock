use anyhow::{Context, Result, anyhow, ensure};
use elf64::{Elf, SegmentKind};
use native_abi::address::LOADER;

use crate::cargo;
use crate::paths::{
    BOXES_BINARY, DURABLE_BINARY, LOADER_BINARY, NETWORK_BINARY, Paths, REPLAY_BINARY,
    TAKEOVER_BINARY, WITNESS_PACKAGE,
};

const PAGE_BYTES: u64 = 4096;

// The small code model's reach, and so where every loaded byte must end.
const LOAD_LIMIT: u64 = 1 << 31;

// The kernel loader's segment limit.
const MAX_LOADS: usize = 8;

pub(super) struct Payloads {
    pub(super) witness: Vec<u8>,
    pub(super) loader: Vec<u8>,
}

pub(super) fn build(paths: &Paths, program: &str) -> Result<Payloads> {
    cargo::build_witnesses(paths)?;
    let read = |binary| {
        let path = paths.witness_elf(binary);
        std::fs::read(&path).with_context(|| format!("reading {}", path.display()))
    };
    for binary in [
        WITNESS_PACKAGE,
        BOXES_BINARY,
        NETWORK_BINARY,
        REPLAY_BINARY,
        DURABLE_BINARY,
        TAKEOVER_BINARY,
    ] {
        check(&read(binary)?).with_context(|| format!("{binary} breaks the image contract"))?;
    }
    let witness = read(program)?;
    let loader = flatten(&read(LOADER_BINARY)?).context("packing the flat ring 3 loader")?;
    Ok(Payloads { witness, loader })
}

fn flatten(bytes: &[u8]) -> Result<Vec<u8>> {
    let elf = Elf::parse(bytes).map_err(|error| anyhow!("invalid loader ELF: {error}"))?;
    ensure!(
        elf.entry() == LOADER,
        "loader entry is not at its first byte"
    );
    let mut output = Vec::new();
    for segment in elf.segments() {
        ensure!(
            !matches!(
                segment.kind(),
                SegmentKind::Dynamic | SegmentKind::Interpreter | SegmentKind::ThreadLocal
            ),
            "the flat loader has a dynamic, interpreter or TLS segment"
        );
        if segment.kind() != SegmentKind::Load || segment.memory_size() == 0 {
            continue;
        }
        ensure!(!segment.is_writable(), "the flat loader has writable data");
        ensure!(
            segment.file_size() == segment.memory_size() && segment.contents_fit(bytes.len()),
            "the flat loader has a truncated or uninitialized segment"
        );
        let start = segment
            .address()
            .checked_sub(LOADER)
            .context("load below the loader entry")?;
        let end = start
            .checked_add(segment.memory_size())
            .context("loader span overflow")?;
        ensure!(end <= 1024 * 1024, "the flat loader exceeds 1 MiB");
        ensure!(
            start as usize >= output.len(),
            "loader segments overlap or are out of order"
        );
        ensure!(
            !output.is_empty() || (start == 0 && segment.is_executable()),
            "the first loader segment is not its executable entry"
        );
        output.resize(start as usize, 0);
        let offset = segment.offset() as usize;
        output.extend_from_slice(&bytes[offset..offset + segment.file_size() as usize]);
    }
    ensure!(!output.is_empty(), "the flat loader has no loadable bytes");
    Ok(output)
}

fn check(bytes: &[u8]) -> Result<()> {
    let prefix = &bytes[..bytes.len().min(PAGE_BYTES as usize)];
    let elf = Elf::parse(prefix)
        .map_err(|error| anyhow!("unusable x86_64 executable header in the first page: {error}"))?;
    let segments: Vec<_> = elf.segments().collect();
    ensure!(
        segments
            .first()
            .is_some_and(|text| text.kind() == SegmentKind::Load && text.is_executable()),
        "program header 0 is not the text load"
    );
    let mut loads = 0;
    for segment in segments {
        let at = segment.address();
        match segment.kind() {
            SegmentKind::Dynamic | SegmentKind::Interpreter | SegmentKind::ThreadLocal => {
                return Err(anyhow!("it has a dynamic section, interpreter or TLS"));
            }
            SegmentKind::Load => {
                loads += 1;
                ensure!(
                    at.is_multiple_of(PAGE_BYTES),
                    "a load at {at:#x} is not page aligned"
                );
                ensure!(
                    !segment.is_write_execute(),
                    "the load at {at:#x} is writable and executable"
                );
                ensure!(segment.memory_size() != 0, "the load at {at:#x} is empty");
                ensure!(
                    segment.contents_fit(bytes.len()) && !segment.is_oversized(),
                    "the load at {at:#x} has an invalid file extent"
                );
                ensure!(
                    at.checked_add(segment.memory_size())
                        .is_some_and(|end| end <= LOAD_LIMIT),
                    "the load at {at:#x} ends above 2 GiB"
                );
            }
            _ => {}
        }
    }
    ensure!(
        loads <= MAX_LOADS,
        "it has {loads} loads, more than {MAX_LOADS}"
    );
    Ok(())
}
