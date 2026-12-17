use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use linux_boot::{BOOT_PAGE_BYTES, Entry64, IDENTITY_TABLE_PAGES, STAGING_PREFIX_BYTES, stage_boot};

pub(crate) fn report(path: &Path, ram_mib: u32, command_line: &str) -> Result<()> {
    let metadata = path
        .metadata()
        .with_context(|| format!("examining {}", path.display()))?;
    ensure!(metadata.is_file(), "expected a regular Linux kernel image");
    let mut image = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let metadata = image.metadata().context("reading Linux image metadata")?;
    ensure!(metadata.is_file(), "expected a regular Linux kernel image");
    let mut prefix = [0; STAGING_PREFIX_BYTES];
    image
        .read_exact(&mut prefix)
        .context("reading Linux setup header")?;

    let mut parameters = [0; BOOT_PAGE_BYTES];
    let mut command = [0; BOOT_PAGE_BYTES];
    let staged = stage_boot(
        &prefix,
        metadata.len(),
        u64::from(ram_mib) << 20,
        command_line.as_bytes(),
        &mut parameters,
        &mut command,
    )?;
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
        staged.parameters().start,
        staged.parameters().end,
        staged.command_line().start,
        staged.command_line().end
    );
    println!(
        "GDT at {:#x}, limit {:#x}; CS={:#x}, DS/ES/SS={:#x}",
        Entry64::GDTR_BASE,
        Entry64::GDTR_LIMIT,
        Entry64::CS,
        Entry64::DATA_SELECTOR
    );
    println!(
        "RIP={:#x}, RSI={:#x}, RFLAGS={:#x}",
        entry.rip, entry.rsi, Entry64::RFLAGS
    );
    let mut tables = [[0; BOOT_PAGE_BYTES]; IDENTITY_TABLE_PAGES];
    staged.write_identity_tables(&mut tables);
    let used = tables
        .iter()
        .filter(|page| page.iter().any(|&byte| byte != 0))
        .count();
    println!(
        "CR3={:#x}; {used} populated table pages in {IDENTITY_TABLE_PAGES} reserved pages",
        Entry64::CR3
    );
    for run in staged.identity_runs() {
        println!(
            "identity map {:#x}..{:#x} with {} KiB pages",
            run.bytes.start,
            run.bytes.end,
            run.page_bytes / 1024
        );
    }
    Ok(())
}
