use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use linux_boot::{
    BOOT_PAGE_BYTES, Entry64, IDENTITY_TABLE_PAGES, STAGING_PREFIX_BYTES, StagedBoot, stage_boot,
};

pub(crate) fn report(path: &Path, ram_mib: u32, command_line: &str) -> Result<()> {
    let mut image = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let metadata = image
        .metadata()
        .with_context(|| format!("examining {}", path.display()))?;
    ensure!(metadata.is_file(), "expected a regular Linux kernel image");
    let mut prefix = [0; STAGING_PREFIX_BYTES];
    image
        .read_exact(&mut prefix)
        .context("reading the Linux setup header")?;

    let mut parameters = [0; BOOT_PAGE_BYTES];
    let mut command = [0; BOOT_PAGE_BYTES];
    let staged = stage_boot(
        &prefix,
        metadata.len(),
        u64::from(ram_mib) << 20,
        command_line.as_bytes(),
        &mut parameters,
        &mut command,
    )
    .with_context(|| format!("staging the boot pages for {}", path.display()))?;
    let entry = staged.entry64();
    let protocol = staged.protocol();
    let plan = staged.kernel();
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
    println!(
        "boot parameters {:#x}..{:#x}; command page {:#x}..{:#x}",
        StagedBoot::PARAMETERS.start,
        StagedBoot::PARAMETERS.end,
        StagedBoot::COMMAND_LINE.start,
        StagedBoot::COMMAND_LINE.end
    );
    println!(
        "GDT at {:#x}, limit {:#x}; CS={:#x} {:#018x}, DS/ES/SS={:#x} {:#018x}",
        Entry64::GDTR_BASE,
        Entry64::GDTR_LIMIT,
        Entry64::CS,
        Entry64::CODE_DESCRIPTOR,
        Entry64::DATA_SELECTOR,
        Entry64::DATA_DESCRIPTOR
    );
    println!(
        "RIP={:#x}, RSI={:#x}, RFLAGS={:#x}, CR3={:#x}",
        entry.rip,
        entry.rsi,
        Entry64::RFLAGS,
        Entry64::CR3
    );
    let mut tables = vec![[0; BOOT_PAGE_BYTES]; IDENTITY_TABLE_PAGES];
    let pages = tables
        .as_mut_slice()
        .try_into()
        .context("sizing the identity tables")?;
    staged.write_identity_tables(pages);
    let used = tables
        .iter()
        .filter(|page| page.iter().any(|&byte| byte != 0))
        .count();
    let mapped = staged.identity_map();
    println!(
        "identity map {:#x}..{:#x} with 2 MiB pages; {used} of {IDENTITY_TABLE_PAGES} reserved table pages populated",
        mapped.start, mapped.end
    );
    Ok(())
}
