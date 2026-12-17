use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use linux_boot::{HEADER_BYTES, KernelImage};

pub(crate) fn report(path: &Path, ram_mib: u32) -> Result<()> {
    let mut image = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let metadata = image.metadata().context("reading Linux image metadata")?;
    ensure!(metadata.is_file(), "expected a regular Linux kernel image");
    let mut prefix = [0; HEADER_BYTES];
    image
        .read_exact(&mut prefix)
        .context("reading Linux setup header")?;
    let kernel = KernelImage::parse(&prefix, metadata.len())?;
    let plan = kernel.place(0x100000..(u64::from(ram_mib) << 20))?;
    let protocol = kernel.protocol();
    println!(
        "Linux/x86 boot protocol {}.{}",
        protocol >> 8,
        protocol & 0xff
    );
    println!(
        "copy file {:#x}..{:#x} to guest {:#x}..{:#x}",
        plan.file.start, plan.file.end, plan.destination.start, plan.destination.end
    );
    println!(
        "reserve guest {:#x}..{:#x}; 64-bit entry {:#x}",
        plan.reserved.start, plan.reserved.end, plan.entry
    );
    Ok(())
}
