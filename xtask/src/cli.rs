use std::ffi::OsString;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::cargo::Profile;
use crate::image::{Kernel, PinMode};
use crate::model::Part;
use crate::qemu::takeover::loss::Loss;
use crate::vmware::Machine;

pub const HELP: &str = "\
cargo xtask: build orchestrator for The Wizard's Bedrock

USAGE:
    cargo xtask <TASK> [OPTIONS]

BUILD TASKS:
    build             compile the kernel
    image             build a bootable UEFI disk image
    run               build an image and boot it in QEMU
    vmware            build an image and generate a VMware Workstation VM

CHECK TASKS:
    check             cargo check, host and kernel targets
    clippy            cargo clippy, host and kernel targets
    fmt               format the workspace
    test              run the host test suite
    test-boot         boot a self-test kernel in QEMU and require its verdict
    boot-check        boot the shipped kernel and require it to settle
    store-check       publish, reassign and reopen an image on raw QEMU NVMe
    degraded-check    boot without x2apic, then without an IOMMU; require every refusal
    supply-chain      verify lock sources, licenses and the inventory
    verify-vendor     check vendored binaries against their CHECKSUMS files
    ci                fmt --check, clippy, test, supply-chain, verify-vendor,
                      test-boot --release, test-boot --debug, boot-check, degraded-check, store-check

NOT IN CI:
    world-check --kvm time sixteen world clones and an NVMe resume on both block sizes
    world-probe       run the same functional checks and report times without qualification
    box-check --kvm   boot one Linux box, clone it sixteen times and require every answer;
                      needs nested VMX and 2 GiB; with --microvm, first time snapshot restores
                      of a Firecracker microVM on the same machine; with --vmware-devices, use
                      an 82574L NIC and media on the NVMe boot volume instead of VirtIO
    linux-image       build target/linux/ from pinned downloads: vmlinuz, initramfs, root.img
    linux-image-plan <bzImage> <RAM-MiB> [CMDLINE [INITRAMFS]]
                      plan a Linux kernel load and stage its boot parameters
    vmx-smoke         run an opt-in nested VMX exit witness under KVM
    ipc-bench         generate a channel throughput machine, or run it in QEMU with --
    qualify-drivers   run all six driver checks serially and report every failure
    recovery-check    require all six durable driver recoveries in under 50 ms
    block-bench       compare kernel and fenced VirtIO block reads on four QEMU processors
    e1000e-check      compare kernel and fenced 82574L on four CPUs
    net-bench         compare kernel and fenced multiqueue VirtIO network drivers
    nvme-bench        compare four kernel and fenced NVMe hardware queues
    net-check         exchange Ethernet frames with two fenced VirtIO driver generations
    echo-check        echo TCP connections from this host through two tenants' stacks beside a
                      hostile one, on a VirtIO card and then on an 82574L; needs a Linux host
                      but no privileges
    crash-log-check   panic, reset the machine and require the next boot to report the panic
    replay-check      record two programs, replay each 100 times to the same digest or failure,
                      and require an altered log to stop at the altered record
    durable-check     kill a TCP server's world in the middle of a stream, take it over from its
                      copied log and require that its client sees no reset and no wrong byte
    takeover-check    lose machines and links under one TCP connection that two KVM machines serve,
                      judge every frame, and time the answers alone and with a standby; needs a
                      Linux host
    model-check       run TLC over the models (needs java)
    verify            run Verus over the proven crates (needs verus)
    qualify-vmware    check the serial log of a VMware boot of the generated machine
    debug             open the debug kernel at kmain in GDB
    clean             remove build output

OPTIONS:
    --release         build optimised (default)
    --debug           build unoptimised
                      build/image/run/test-boot/boot-check/degraded-check only
    --check           fmt only: do not rewrite
    --all             clean only: also remove the generated vm/ directory
    --shipped         vmware tasks: select the image users boot, not self-test
    --vmx-smoke       vmware tasks: select the nested VMX exit witness
    --boxes           vmware tasks: select the Linux box machine; its network peer is the
                      gateway of VMware's NAT network
    --four-cpus       test-boot: repeat the self-test boot with four processors
    --kvm             world-check: required, since the bars are for a real processor
                      box-check: required, since a guest needs the host's VMX
    --microvm         box-check: also time microVM snapshot restores
    --vmware-devices  box-check: give the machine the devices VMware offers
    --per-cpu-pins    ipc-bench: use one world pin publication slot per processor
    --quiescent-pins  ipc-bench: reclaim after observing processor quiescence
    --part=K/N        model-check: run every Nth configuration, starting at the Kth
    --seed=N          takeover-check: draw the same as the run that printed this seed
    --loss=KIND       takeover-check: try one kind of loss alone and time nothing: primary-killed,
                      standby-killed, link-cut, primary-cut-off, primary-stopped or
                      standby-stopped
    --timings         e1000e-check: report guest publication and wake timings
    --message-format=<FMT>
                      check only: forwarded to cargo
    -h, --help        print this help
    -- <ARGS>...      run and ipc-bench: pass ARGS through to QEMU

ENVIRONMENT:
    QEMU              path to qemu-system-x86_64; overrides QEMU_DIR and PATH
    QEMU_DIR          directory containing that executable
    QEMU_FIRMWARE_CODE, QEMU_FIRMWARE_VARS
                      edk2 code and variable-store images; override the search
    GDB               gdb used by debug; defaults to gdb on PATH
";

pub(crate) const TAKEOVER_NETWORK: &str = "takeover-network";

#[derive(Clone, PartialEq, Eq, Debug)]
pub enum Task {
    Help,
    Build(Profile),
    Image(Profile),
    Run {
        profile: Profile,
        qemu_args: Vec<OsString>,
    },
    IpcBench {
        kernel: Kernel,
        qemu_args: Option<Vec<OsString>>,
    },
    QualifyDrivers,
    RecoveryCheck,
    BlockBench,
    E1000eCheck {
        timings: bool,
    },
    NetBench,
    NvmeBench,
    NetCheck,
    EchoCheck,
    CrashLogCheck,
    ReplayCheck,
    DurableCheck,
    TakeoverCheck {
        seed: Option<u64>,
        loss: Option<Loss>,
    },
    // `takeover-check` starts this in its network namespace.
    TakeoverNetwork {
        image: PathBuf,
        seed: u64,
        loss: Option<Loss>,
    },
    StoreCheck,
    WorldCheck,
    BoxCheck {
        microvm: bool,
        devices: Devices,
    },
    WorldProbe,
    VmxSmoke,
    LinuxImage,
    LinuxImagePlan {
        image: PathBuf,
        ram_mib: u32,
        command_line: String,
        initramfs: Option<PathBuf>,
    },
    Vmware {
        machine: Machine,
    },
    QualifyVmware {
        machine: Machine,
    },
    Check {
        message_format: Option<String>,
    },
    Clippy,
    Fmt(FmtMode),
    Test,
    TestBoot {
        profile: Profile,
        four_cpus: bool,
    },
    BootCheck(Profile),
    DegradedCheck(Profile),
    VerifyVendor,
    SupplyChain,
    ModelCheck {
        part: Part,
    },
    Verify,
    Debug,
    Ci,
    Clean(CleanScope),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum FmtMode {
    Write,
    Check,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum Devices {
    #[default]
    Virtio,
    Vmware,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum CleanScope {
    Build,
    Everything,
}

#[derive(Default, Debug)]
struct Options {
    profile: Option<Profile>,
    message_format: Option<String>,
    check: bool,
    all: bool,
    shipped: bool,
    vmx_smoke: bool,
    boxes: bool,
    part: Option<Part>,
    kvm: bool,
    four_cpus: bool,
    pins: Option<PinMode>,
    timings: bool,
    seed: Option<u64>,
    loss: Option<Loss>,
    microvm: bool,
    devices: Devices,
    passthrough: Option<Vec<OsString>>,
}

pub fn parse<I: IntoIterator<Item = OsString>>(args: I) -> Result<Task> {
    let mut args = args.into_iter();
    let Some(first) = args.next() else {
        bail!("no task given");
    };
    let name = first.to_string_lossy().into_owned();
    if matches!(name.as_str(), "-h" | "--help" | "help") {
        return Ok(Task::Help);
    }

    if name == "linux-image-plan" {
        let [image, size, command_line, initramfs, extra] = core::array::from_fn(|_| args.next());
        return match (image, size, extra) {
            (Some(help), None, None) if help == "--help" || help == "-h" => Ok(Task::Help),
            (Some(image), Some(size), None) => {
                let ram_mib = size
                    .to_str()
                    .and_then(|size| size.parse::<u32>().ok())
                    .filter(|&mib| mib > 0)
                    .context("guest RAM size must be a positive whole number of MiB")?;
                let command_line = command_line
                    .as_deref()
                    .map(|value| value.to_str().context("command line must be valid UTF-8"))
                    .transpose()?
                    .unwrap_or_default()
                    .to_owned();
                Ok(Task::LinuxImagePlan {
                    image: image.into(),
                    ram_mib,
                    command_line,
                    initramfs: initramfs.map(PathBuf::from),
                })
            }
            _ => bail!(
                "usage: cargo xtask linux-image-plan <bzImage> <RAM-MiB> [CMDLINE [INITRAMFS]]"
            ),
        };
    }

    if name == TAKEOVER_NETWORK {
        let (Some(image), Some(seed)) = (args.next(), args.next()) else {
            bail!("only `takeover-check` runs `{name}`");
        };
        return Ok(Task::TakeoverNetwork {
            image: image.into(),
            seed: parse_seed(&seed.to_string_lossy())?,
            loss: args
                .next()
                .map(|loss| parse_loss(&loss.to_string_lossy()))
                .transpose()?,
        });
    }

    let mut options = Options::default();
    while let Some(argument) = args.next() {
        let flag = argument.to_string_lossy().into_owned();
        match flag.as_str() {
            "--release" => options.profile = Some(Profile::Release),
            "--debug" => options.profile = Some(Profile::Dev),
            "--check" => options.check = true,
            "--all" => options.all = true,
            "--shipped" => options.shipped = true,
            "--vmx-smoke" => options.vmx_smoke = true,
            "--boxes" => options.boxes = true,
            "--four-cpus" => options.four_cpus = true,
            "--kvm" => options.kvm = true,
            "--timings" => options.timings = true,
            "--microvm" => options.microvm = true,
            "--vmware-devices" => options.devices = Devices::Vmware,
            "--per-cpu-pins" | "--quiescent-pins" => {
                let pins = if flag == "--per-cpu-pins" {
                    PinMode::PerCpu
                } else {
                    PinMode::Quiescent
                };
                if options.pins.replace(pins).is_some() {
                    bail!("select only one IPC benchmark pin mode");
                }
            }
            "-h" | "--help" => return Ok(Task::Help),
            "--" => {
                options.passthrough = Some(args.by_ref().collect());
                break;
            }
            _ => match flag.split_once('=') {
                Some(("--message-format", format)) => {
                    options.message_format = Some(format.to_string());
                }
                Some(("--seed", seed)) => options.seed = Some(parse_seed(seed)?),
                Some(("--loss", loss)) => options.loss = Some(parse_loss(loss)?),
                Some(("--part", part)) => options.part = Some(Part::parse(part)?),
                _ => bail!("unknown option `{flag}`"),
            },
        }
    }
    require_options_apply(&name, &options)?;
    task_named(&name, options)
}

fn parse_seed(seed: &str) -> Result<u64> {
    seed.parse().context("a seed must be a whole number")
}

fn parse_loss(name: &str) -> Result<Loss> {
    Loss::ALL
        .into_iter()
        .find(|loss| loss.name() == name)
        .with_context(|| format!("no loss is named `{name}`"))
}

fn require_options_apply(name: &str, options: &Options) -> Result<()> {
    let profiled = matches!(
        name,
        "build" | "image" | "run" | "test-boot" | "boot-check" | "degraded-check"
    );
    if options.profile.is_some() && !profiled {
        bail!("build profile options do not apply to `{name}`");
    }
    if options.check && name != "fmt" {
        bail!("`--check` does not apply to `{name}`");
    }
    if options.all && name != "clean" {
        bail!("`--all` does not apply to `{name}`");
    }
    if options.shipped && !matches!(name, "vmware" | "qualify-vmware") {
        bail!("`--shipped` does not apply to `{name}`");
    }
    if options.vmx_smoke && !matches!(name, "vmware" | "qualify-vmware") {
        bail!("`--vmx-smoke` does not apply to `{name}`");
    }
    if options.boxes && !matches!(name, "vmware" | "qualify-vmware") {
        bail!("`--boxes` does not apply to `{name}`");
    }
    if [options.vmx_smoke, options.shipped, options.boxes]
        .iter()
        .filter(|&&selected| selected)
        .count()
        > 1
    {
        bail!("select only one VMware image");
    }
    if options.four_cpus && name != "test-boot" {
        bail!("`--four-cpus` does not apply to `{name}`");
    }
    if options.kvm && !matches!(name, "world-check" | "box-check") {
        bail!("`--kvm` does not apply to `{name}`");
    }
    if options.pins.is_some() && name != "ipc-bench" {
        bail!("IPC benchmark pin options do not apply to `{name}`");
    }
    if options.timings && name != "e1000e-check" {
        bail!("`--timings` does not apply to `{name}`");
    }
    if options.seed.is_some() && name != "takeover-check" {
        bail!("`--seed` does not apply to `{name}`");
    }
    if options.loss.is_some() && name != "takeover-check" {
        bail!("`--loss` does not apply to `{name}`");
    }
    if options.microvm && name != "box-check" {
        bail!("`--microvm` does not apply to `{name}`");
    }
    if options.devices != Devices::Virtio && name != "box-check" {
        bail!("`--vmware-devices` does not apply to `{name}`");
    }
    if options.message_format.is_some() && name != "check" {
        bail!("`--message-format` does not apply to `{name}`");
    }
    if options.part.is_some() && name != "model-check" {
        bail!("`--part` does not apply to `{name}`");
    }
    if options.passthrough.is_some() && !matches!(name, "run" | "ipc-bench") {
        bail!("`--` passthrough does not apply to `{name}`");
    }
    Ok(())
}

fn task_named(name: &str, options: Options) -> Result<Task> {
    let profile = options.profile.unwrap_or_default();
    let machine = if options.boxes {
        Machine::Boxes
    } else if options.vmx_smoke {
        Machine::Kernel(Kernel::VmxSmoke)
    } else if options.shipped {
        Machine::Kernel(Kernel::Shipped)
    } else {
        Machine::Kernel(Kernel::SelfTest)
    };
    Ok(match name {
        "build" => Task::Build(profile),
        "image" => Task::Image(profile),
        "run" => Task::Run {
            profile,
            qemu_args: options.passthrough.unwrap_or_default(),
        },
        "ipc-bench" => Task::IpcBench {
            kernel: Kernel::IpcBench(options.pins.unwrap_or_default()),
            qemu_args: options.passthrough,
        },
        "qualify-drivers" => Task::QualifyDrivers,
        "recovery-check" => Task::RecoveryCheck,
        "block-bench" => Task::BlockBench,
        "e1000e-check" => Task::E1000eCheck {
            timings: options.timings,
        },
        "net-bench" => Task::NetBench,
        "nvme-bench" => Task::NvmeBench,
        "net-check" => Task::NetCheck,
        "echo-check" => Task::EchoCheck,
        "crash-log-check" => Task::CrashLogCheck,
        "replay-check" => Task::ReplayCheck,
        "durable-check" => Task::DurableCheck,
        "takeover-check" => Task::TakeoverCheck {
            seed: options.seed,
            loss: options.loss,
        },
        "store-check" => Task::StoreCheck,
        "world-check" if options.kvm => Task::WorldCheck,
        "world-check" => bail!("`world-check` times the host's processor; pass `--kvm`"),
        "box-check" if options.kvm => Task::BoxCheck {
            microvm: options.microvm,
            devices: options.devices,
        },
        "box-check" => bail!("`box-check` runs guests on the host's VMX; pass `--kvm`"),
        "world-probe" => Task::WorldProbe,
        "linux-image" => Task::LinuxImage,
        "vmx-smoke" => Task::VmxSmoke,
        "vmware" => Task::Vmware { machine },
        "qualify-vmware" => Task::QualifyVmware { machine },
        "check" => Task::Check {
            message_format: options.message_format,
        },
        "clippy" => Task::Clippy,
        "fmt" if options.check => Task::Fmt(FmtMode::Check),
        "fmt" => Task::Fmt(FmtMode::Write),
        "test" => Task::Test,
        "test-boot" => Task::TestBoot {
            profile,
            four_cpus: options.four_cpus,
        },
        "boot-check" => Task::BootCheck(profile),
        "degraded-check" => Task::DegradedCheck(profile),
        "supply-chain" => Task::SupplyChain,
        "verify-vendor" => Task::VerifyVendor,
        "model-check" => Task::ModelCheck {
            part: options.part.unwrap_or_default(),
        },
        "verify" => Task::Verify,
        "debug" => Task::Debug,
        "ci" => Task::Ci,
        "clean" if options.all => Task::Clean(CleanScope::Everything),
        "clean" => Task::Clean(CleanScope::Build),
        other => bail!("unknown task `{other}`"),
    })
}
