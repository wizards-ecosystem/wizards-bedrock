pub(crate) mod archive;
pub(crate) mod inputs;
mod oci;
mod squashfs;
pub(crate) mod tree;

use std::fs::File;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, ensure};
use linux_boot::{
    BOOT_PAGE_BYTES, BootPages, BootRequest, Entry64, IDENTITY_TABLE_PAGES, RNG_SEED_BYTES,
    STAGING_PREFIX_BYTES, StagedBoot, stage_boot,
};

use self::inputs::Inputs;
use self::tree::Tree;
use crate::paths::Paths;

// virtio_pci and vmgenid are built into the kernel.
const MODULES: &[&str] = &[
    "kernel/drivers/block/virtio_blk.ko",
    "kernel/drivers/net/virtio_net.ko",
    "kernel/drivers/char/hw_random/virtio-rng.ko",
    "kernel/fs/squashfs/squashfs.ko",
    "kernel/fs/overlayfs/overlay.ko",
];

pub(crate) const ARTIFACTS: [&str; 3] = ["vmlinuz", "initramfs", "root.img"];

pub(crate) fn build(paths: &Paths) -> Result<()> {
    let inputs = Inputs::open(paths)?;
    let kernel = inputs.read("kernel")?;
    let modules = archive::gunzip(&inputs.read("modules")?).context("unpacking the modules")?;
    let mut root = archive::gunzip(&inputs.read("userland")?)
        .and_then(|tar| archive::read_tar(&tar))
        .context("unpacking the userland")?;
    let initramfs = initramfs(&root, &modules)?;

    root.file("usr/bin/crun", 0o755, inputs.read("crun")?);
    root.file("usr/bin/jq", 0o755, inputs.read("jq")?);
    root.file(
        "usr/sbin/box",
        0o755,
        include_bytes!("linux_image/guest/box"),
    );
    oci::install(&mut root, "usr/share/box/image")?;
    let root = squashfs::write(&root).context("writing the root filesystem")?;

    let directory = paths.target_dir().join("linux");
    std::fs::create_dir_all(&directory)
        .with_context(|| format!("creating {}", directory.display()))?;
    for (name, bytes) in ARTIFACTS.into_iter().zip([kernel, initramfs, root]) {
        let path = directory.join(name);
        std::fs::write(&path, &bytes).with_context(|| format!("writing {}", path.display()))?;
        println!(
            "[xtask] {} {} bytes, sha256 {}",
            path.display(),
            bytes.len(),
            crate::sha256::hex(&crate::sha256::digest(&bytes))
        );
    }
    Ok(())
}

fn initramfs(userland: &Tree, modules: &[u8]) -> Result<Vec<u8>> {
    let files = archive::read_cpio_files(modules).context("reading the modules")?;
    let (base, dependencies) = files
        .iter()
        .find_map(|(path, bytes)| Some((path.strip_suffix("modules.dep")?, bytes)))
        .context("the modules have no modules.dep")?;
    let dependencies = core::str::from_utf8(dependencies)?;

    let mut tree = Tree::new();
    for directory in ["dev", "image", "overlay", "root"] {
        tree.directory(directory);
    }
    tree.copy_from(userland, "bin/busybox")?;
    tree.copy_from(userland, "lib/ld-musl-x86_64.so.1")?;
    tree.file("init", 0o755, include_bytes!("linux_image/guest/init"));
    let mut order: Vec<&str> = Vec::new();
    for module in MODULES {
        let needs = dependencies
            .lines()
            .find_map(|line| line.strip_prefix(module)?.strip_prefix(':'))
            .with_context(|| format!("modules.dep has no {module}"))?;
        for path in needs.split_whitespace().rev().chain([*module]) {
            let name = path.rsplit('/').next().unwrap_or(path);
            if order.contains(&name) {
                continue;
            }
            let bytes = files
                .get(format!("{base}{path}").as_str())
                .with_context(|| format!("the modules have no {path}"))?;
            tree.file(&format!("modules/{name}"), 0o644, *bytes);
            order.push(name);
        }
    }
    tree.file("modules/order", 0o644, order.join("\n") + "\n");
    archive::write_cpio(&tree)
}

pub(crate) fn report(
    path: &Path,
    ram_mib: u32,
    command_line: &str,
    initramfs: Option<&Path>,
) -> Result<()> {
    let mut image = File::open(path).with_context(|| format!("opening {}", path.display()))?;
    let metadata = image
        .metadata()
        .with_context(|| format!("examining {}", path.display()))?;
    ensure!(metadata.is_file(), "expected a regular Linux kernel image");
    let mut prefix = [0; STAGING_PREFIX_BYTES];
    image
        .read_exact(&mut prefix)
        .context("reading the Linux setup header")?;

    let initrd_bytes = match initramfs {
        Some(path) => std::fs::metadata(path)
            .with_context(|| format!("examining {}", path.display()))?
            .len(),
        None => 0,
    };

    let staged = stage_boot(
        &BootRequest {
            prefix: &prefix,
            file_bytes: metadata.len(),
            ram_bytes: u64::from(ram_mib) << 20,
            command_line: command_line.as_bytes(),
            initrd_bytes,
            acpi: None,
            rng_seed: &[0; RNG_SEED_BYTES],
        },
        BootPages {
            parameters: &mut [0; BOOT_PAGE_BYTES],
            command_line: &mut [0; BOOT_PAGE_BYTES],
            setup_data: &mut [0; BOOT_PAGE_BYTES],
        },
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
    if initramfs.is_some() {
        let initrd = staged.initrd();
        println!("initrd guest {:#x}..{:#x}", initrd.start, initrd.end);
    }
    println!(
        "boot parameters {:#x}..{:#x}; command page {:#x}..{:#x}; setup data {:#x}..{:#x}",
        StagedBoot::PARAMETERS.start,
        StagedBoot::PARAMETERS.end,
        StagedBoot::COMMAND_LINE.start,
        StagedBoot::COMMAND_LINE.end,
        StagedBoot::SETUP_DATA.start,
        StagedBoot::SETUP_DATA.end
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
