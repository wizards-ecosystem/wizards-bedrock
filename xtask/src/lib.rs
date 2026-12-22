// xtask takes no workspace lints, so unsafe code is forbidden here instead.
#![forbid(unsafe_code)]

mod cargo;
pub mod cli;
mod debugger;
mod elf;
mod image;
mod json;
mod linux_image;
mod microvm;
mod model;
mod paths;
mod platform_acpi;
mod qemu;
mod qmp;
mod sha256;
mod supply_chain;
mod tasks;
mod vendor;
mod verify;
mod vmware;

use anyhow::Result;

use crate::cli::Task;
use crate::image::Kernel;
use crate::paths::{Paths, RunDirectory};
use crate::vmware::Machine;

pub fn run(task: Task) -> Result<()> {
    let paths = Paths::discover()?;
    match task {
        Task::Help => {
            println!("{}", cli::HELP);
            Ok(())
        }
        Task::Build(profile) => cargo::build_kernel(&paths, profile, &[]).map(drop),
        Task::Image(profile) => {
            image::build(&paths, profile, Kernel::Shipped, &paths.image(), None)
        }
        Task::Run { profile, qemu_args } => {
            let run = RunDirectory::create(&paths)?;
            image::build(&paths, profile, Kernel::Shipped, &run.image(), None)?;
            qemu::run(&run, &qemu_args)
        }
        Task::IpcBench {
            kernel,
            qemu_args: None,
        } => vmware::generate(&paths, Machine::Kernel(kernel)),
        Task::Vmware { machine } => vmware::generate(&paths, machine),
        Task::IpcBench {
            kernel,
            qemu_args: Some(qemu_args),
        } => {
            let run = RunDirectory::create(&paths)?;
            image::build(&paths, cargo::Profile::Release, kernel, &run.image(), None)?;
            qemu::run(&run, &qemu_args)
        }
        Task::QualifyDrivers => qualify_drivers(),
        Task::RecoveryCheck => exercise(&paths, Kernel::Shipped, qemu::recovery_check),
        Task::BlockBench => {
            let run = RunDirectory::create(&paths)?;
            image::build(
                &paths,
                cargo::Profile::Release,
                Kernel::BlockBench,
                &run.image(),
                None,
            )?;
            qemu::block_bench(&paths, &run.image())
        }
        Task::StoreCheck => tasks::store_check(&paths),
        Task::WorldCheck => exercise(&paths, Kernel::ShippedOnKvm, qemu::store::world::qualify),
        Task::BoxCheck { microvm, devices } => qemu::boxes::check(&paths, microvm, devices),
        Task::WorldProbe => exercise(&paths, Kernel::Shipped, qemu::store::world::probe),
        Task::LinuxImagePlan {
            image,
            ram_mib,
            command_line,
            initramfs,
        } => linux_image::report(&image, ram_mib, &command_line, initramfs.as_deref()),
        Task::LinuxImage => linux_image::build(&paths),
        Task::VmxSmoke => qemu::vmx_smoke(&paths),
        Task::E1000eCheck { timings: false } => {
            exercise(&paths, Kernel::E1000eWitness, qemu::e1000e::exercise)
        }
        Task::E1000eCheck { timings: true } => {
            exercise(&paths, Kernel::E1000eTimings, qemu::e1000e::timings)
        }
        Task::NetBench => exercise(&paths, Kernel::NetBench, |run| {
            qemu::network::bench(run, &paths)
        }),
        Task::NvmeBench => exercise(&paths, Kernel::NvmeBench, qemu::nvme::bench),
        Task::NetCheck => exercise(&paths, Kernel::NetworkWitness, qemu::network::exercise),
        Task::EchoCheck => qemu::echo::check(&paths),
        Task::CrashLogCheck => exercise(&paths, Kernel::CrashProbe, qemu::crash_log_check),
        Task::ReplayCheck => qemu::replay::check(&paths),
        Task::DurableCheck => qemu::durable::check(&paths),
        Task::TakeoverCheck { seed, loss } => qemu::takeover::check(&paths, seed, loss),
        Task::TakeoverNetwork { image, seed, loss } => {
            qemu::takeover::within_namespace(&paths, &image, seed, loss)
        }
        Task::QualifyVmware { machine } => vmware::qualify(&paths, machine),
        Task::Check { message_format } => tasks::check(&paths, message_format.as_deref()),
        Task::Clippy => tasks::clippy(&paths),
        Task::Fmt(mode) => tasks::fmt(&paths, mode),
        Task::Test => tasks::test(&paths),
        Task::TestBoot { profile, four_cpus } => tasks::test_boot(&paths, profile, four_cpus),
        Task::BootCheck(profile) => tasks::boot_check(&paths, profile),
        Task::DegradedCheck(profile) => tasks::degraded_check(&paths, profile),
        Task::VerifyVendor => vendor::verify(&paths),
        Task::SupplyChain => supply_chain::verify(&paths),
        Task::ModelCheck { part } => model::verify(&paths, part),
        Task::Verify => verify::verify(&paths),
        Task::Debug => debugger::run(&paths),
        Task::Ci => tasks::ci(&paths),
        Task::Clean(scope) => tasks::clean(&paths, scope),
    }
}

fn exercise(
    paths: &Paths,
    kernel: Kernel,
    check: impl FnOnce(&RunDirectory) -> Result<()>,
) -> Result<()> {
    let run = RunDirectory::create(paths)?;
    image::build(paths, cargo::Profile::Release, kernel, &run.image(), None)?;
    check(&run)
}

fn qualify_drivers() -> Result<()> {
    let mut failures = Vec::new();
    for (name, task) in [
        ("recovery-check", Task::RecoveryCheck),
        ("e1000e-check", Task::E1000eCheck { timings: false }),
        ("block-bench", Task::BlockBench),
        ("nvme-bench", Task::NvmeBench),
        ("net-check", Task::NetCheck),
        ("net-bench", Task::NetBench),
    ] {
        println!("[xtask] qualifying {name}");
        match run(task) {
            Ok(()) => println!("[xtask] {name} passed"),
            Err(reason) => {
                eprintln!("[xtask] {name} failed: {reason:#}");
                failures.push(name);
            }
        }
    }
    anyhow::ensure!(
        failures.is_empty(),
        "driver qualification failed for {}",
        failures.join(", ")
    );
    println!("[xtask] driver qualification passed");
    Ok(())
}
