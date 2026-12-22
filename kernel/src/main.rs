#![no_std]
#![no_main]
// Denied, since `forbid` would refuse the `#[allow(unsafe_code)]` glue `wost::entry!` expands here.
#![deny(unsafe_code)]

#[cfg(all(feature = "selftest", feature = "vmx-smoke"))]
compile_error!("the VMX smoke and standard self-test kernels are separate boot images");

// Nothing may allocate before `mem::init` has run.
extern crate alloc;

mod acpi;
mod arch;
mod arena;
mod banner;
mod channel;
mod console;
mod crash;
mod dev;
mod devfs;
mod e1000e;
mod extension;
mod fs;
mod guest;
mod handle;
mod input;
mod interrupts;
mod iommu;
#[cfg(feature = "ipc-bench")]
mod ipc_bench;
mod log;
mod mem;
mod memory;
mod nvme;
mod nvme_driver;
mod object;
mod panic;
mod passthrough;
mod pci;
mod policy;
mod process;
mod processors;
mod queue;
mod random;
mod rank;
mod reaper;
mod routing;
#[cfg(feature = "selftest")]
mod selftest;
mod space;
mod storage;
mod theme;
mod thread;
mod time;
mod timepage;
mod tmpfs;
mod trace;
mod user;
mod vfs;
mod virtio_pci;
#[cfg(feature = "vmx-smoke")]
mod vmx_smoke;
mod wait;
mod world;

use core::fmt::Write;
use core::sync::atomic::{AtomicBool, Ordering};

use boot_record::{Fact, Protections, Record};
use wost::arch::current::{cpu, segment, task, xstate};
use wost::boot::BootInfo;
use wost::sync::{Leaf, SpinLock};

use crate::arch::current::uart::UartError;
use crate::thread::ThreadContext;

::wost::entry!(kernel_main);

fn kernel_main(boot: BootInfo, mut context: ThreadContext) -> ! {
    let early_dma = iommu::secure_handoff(&boot);

    let serial = dev::init_uart();
    info!("The Wizard's Bedrock awakens.");

    match boot.framebuffer {
        Ok(framebuffer) => dev::init_console(framebuffer),
        Err(reason) => warn!("framebuffer: {reason}"),
    }

    // Checked only once both consoles are up, so either one shows why the boot stopped.
    let mut early_dma = match early_dma {
        Ok(boundary) => boundary,
        Err(reason) => panic!("DMA-safe boot handoff refused: {reason}"),
    };
    info!("limine: base revision supported");
    info!(
        "iommu: entry DMA fence covers {} PCI function(s), disabled {} inherited bus master(s), retained {} qualified non-requester(s)",
        early_dma.functions(),
        early_dma.disabled(),
        early_dma.retained_non_requesters()
    );
    match early_dma.retained_non_requesters() {
        0 => {
            info!("iommu: entry DMA fence policy strict");
            info!("{}", Record::Fact(Fact::DmaFenceStrict));
        }
        1 => info!(
            "iommu: entry DMA fence retained VMware 440BX 00:00.0 as the qualified non-requester"
        ),
        count => panic!("DMA-safe boot handoff classified {count} non-requesters"),
    }
    match early_dma.quiesced_requesters() {
        0 => {}
        1 => info!(
            "iommu: entry DMA fence quiesced VMware PIIX4 00:07.0 at its masked 8237 controllers; it remains a requester"
        ),
        count => panic!("DMA-safe boot handoff quiesced {count} ISA requesters"),
    }

    if let Some(generation) = boot
        .modules
        .as_ref()
        .ok()
        .and_then(|modules| {
            modules
                .named(boot_record::QUALIFICATION_MODULE.as_bytes())
                .ok()
        })
        .and_then(|module| module.try_into().ok())
        .map(u128::from_le_bytes)
    {
        info!("{}", Record::Qualification(generation));
    }

    // The fault path exists before anything that can fault.
    segment::init();
    arch::current::trap::init();
    info!("cpu: descriptor tables installed");
    if let Err(reason) = cpu::establish_control_state() {
        warn!("cpu: {reason}");
    }
    COUNTER_TRAPPED.store(cpu::counter_is_trapped(), Ordering::Release);
    let protections = cpu::enable_protections();
    info!("cpu: protections {protections}");
    info!(
        "cpu: PCID enabled={}",
        cpu::page_table_context_ids_enabled()
    );
    info!(
        "{}",
        Record::Protections(Protections {
            write_protect: protections.write_protect,
            smep: protections.smep,
            smap: protections.smap,
            umip: protections.umip,
            nx: protections.nx,
        })
    );

    // Before any second thread exists, because every switch saves and restores from here on.
    match xstate::init() {
        Some(extended) => info!(
            "cpu: extended state {} bytes, xcr0 {:#x}{}",
            extended.bytes,
            extended.mask,
            if extended.compacted {
                ", compacted"
            } else {
                ""
            }
        ),
        None => {
            warn!("cpu: extended state unavailable; ring 3 stays closed");
            info!("{}", Record::Fact(Fact::ExtendedStateAbsent));
        }
    }

    let dma_non_requester = early_dma.take_non_requester();
    let dma_quiesced = early_dma.take_quiesced_requester();

    // The first write through an address the bootloader chose, so after the fault path.
    let layout = boot
        .memory
        .as_ref()
        .map(|memory| (*memory.map(), memory.direct()))
        .map_err(|reason| *reason);
    mem::init(boot.memory, early_dma);
    let crash_log = crash::recover();
    let interrupts = mem::init_paging(layout, boot.image, boot.rsdp);
    if let Ok(rsdp) = boot.rsdp {
        iommu::discover(rsdp);
    }
    let processor_table = boot.rsdp.ok().and_then(acpi::processors);

    // The bootloader's stack sits in the unsplittable direct map: it cannot be guarded, only left.
    *HANDOFF.lock_leaf() = Some(Handoff {
        serial,
        interrupts,
        rsdp: boot.rsdp.ok(),
        witness: boot
            .modules
            .as_ref()
            .map_err(|reason| *reason)
            .and_then(|modules| modules.named(b"witness.elf")),
        loader: boot
            .modules
            .and_then(|modules| modules.named(b"loader.bin")),
        dma_non_requester,
        dma_quiesced,
        processors: boot.processors,
        processor_table,
        crash_log,
    });
    match mem::map_boot_stack(&mut context) {
        Some(stack) => task::continue_on_stack(context, stack, boot_continue, GUARDED_STACK),
        None => {
            warn!(
                "boot: staying on the bootloader's stack, which has no guard; ring 3 stays closed"
            );
            boot_continue(&mut context, BOOTLOADER_STACK)
        }
    }
}

// A static: a pointer into the abandoned bootloader stack would point at memory nothing owns.
#[derive(Debug)]
struct Handoff {
    serial: Result<(), UartError>,
    interrupts: Option<acpi::Interrupts>,
    rsdp: Option<u64>,
    witness: Result<&'static [u8], wost::boot::HandoffError>,
    loader: Result<&'static [u8], wost::boot::HandoffError>,
    processors: Result<wost::boot::Processors, wost::boot::HandoffError>,
    processor_table: Option<acpi::ProcessorTable>,
    dma_non_requester: Option<pci_config::QualifiedNonRequester>,
    dma_quiesced: Option<pci_config::QuiescedIsaRequester>,
    crash_log: Option<alloc::vec::Vec<u8>>,
}

static HANDOFF: SpinLock<Leaf, Option<Handoff>> = SpinLock::new(None);

const BOOTLOADER_STACK: usize = 0;
const GUARDED_STACK: usize = 1;

static BOOT_STACK_GUARDED: AtomicBool = AtomicBool::new(false);

pub(crate) fn user_launch_is_safe() -> bool {
    BOOT_STACK_GUARDED.load(Ordering::Acquire)
}

// Read on the boot processor before any thread runs, so no world's raw right has cleared it.
static COUNTER_TRAPPED: AtomicBool = AtomicBool::new(false);

pub(crate) fn counter_trap_is_established() -> bool {
    COUNTER_TRAPPED.load(Ordering::Acquire)
}

fn boot_continue(context: &mut ThreadContext, stack: usize) -> ! {
    BOOT_STACK_GUARDED.store(stack == GUARDED_STACK, Ordering::Release);
    let Some(Handoff {
        serial,
        interrupts,
        rsdp,
        witness,
        loader,
        dma_non_requester,
        dma_quiesced,
        processors,
        processor_table,
        crash_log,
    }) = HANDOFF.lock_leaf().take()
    else {
        panic!("the boot handoff is gone; boot_continue ran twice");
    };

    dev::attach_back_buffer();
    let masked = routing::mask_external_controllers(context, interrupts);

    let provision = storage::survey_the_bus(context, rsdp, dma_non_requester, dma_quiesced);
    let mut store_grant = None;
    let restored = match (provision, loader) {
        (Some(provision), Ok(_)) if provision.step() == ::nvme::StoreStep::Serve => {
            match nvme::serve_store(provision) {
                Ok(grant) => {
                    store_grant = Some(grant);
                    Ok(None)
                }
                Err(reason) => {
                    warn!("nvme-store: Serve refused: {reason:?}");
                    Err(())
                }
            }
        }
        (Some(provision), Ok(_)) if provision.step() == ::nvme::StoreStep::Worlds => {
            match nvme::mount_world_store(provision) {
                Ok(()) => Ok(None),
                Err(reason) => {
                    warn!("nvme-store: Worlds refused: {reason:?}");
                    Err(())
                }
            }
        }
        (Some(provision), Ok(bytes)) => {
            let step = provision.step();
            match nvme::exercise_store(provision, bytes) {
                Ok(restored) => Ok(restored),
                Err(reason) => {
                    warn!("nvme-store: {step:?} refused: {reason:?}");
                    Err(())
                }
            }
        }
        _ => Ok(None),
    };
    storage::survey_the_filesystems();
    interrupts::start(masked.as_ref());
    match random::seed() {
        Ok(source) => info!("random: generator seeded with 256 bits credited from {source}"),
        Err(reason) => warn!("random: {reason}; ring 3 stays closed"),
    }
    processors::bring_up(context, processors, processor_table);
    world::start_root(context);
    thread::adopt_boot(context);
    input::init();
    routing::report_keyboard(masked);
    input::start_poller(context);
    queue::start_worker(context);

    dev::with_console(|console| {
        for line in banner::LINES {
            console.write_line(line);
        }
        // The one message that cannot go to the log it is about.
        if let Err(reason) = serial {
            console.write_line("");
            let _ = writeln!(console, "  no serial log: {reason}");
        }
    });

    #[cfg(feature = "selftest")]
    user::keep(witness);

    // After interrupts are on, because a halting thread needs them to wake.
    thread::start_idle(context);

    #[cfg(feature = "ipc-bench")]
    ipc_bench::run(context);

    #[cfg(feature = "nvme-bench")]
    nvme_driver::bench::run(context);

    #[cfg(feature = "block-bench")]
    virtio_pci::driver::bench::run(context);

    #[cfg(feature = "net-bench")]
    virtio_pci::driver::net_bench::run(context);

    #[cfg(feature = "e1000e-witness")]
    e1000e::bench::run(context);

    #[cfg(feature = "selftest")]
    selftest::run(context);

    #[cfg(feature = "vmx-smoke")]
    vmx_smoke::run(context);

    #[cfg(feature = "qemu-kvm")]
    info!("qemu-kvm: image marker v1");

    #[cfg(feature = "crash-probe")]
    info!("crash-probe: image marker v1");

    match restored {
        Ok(Some(bytes)) => {
            info!("nvme-store: starting the verified loader from NVMe");
            user::boot(
                context,
                Ok(&bytes),
                witness,
                store_grant,
                crash_log.as_deref(),
            );
        }
        Ok(None) => user::boot(context, loader, witness, store_grant, crash_log.as_deref()),
        Err(()) => warn!("nvme-store: image admission failed; ring 3 stays closed"),
    }
    info!(
        "kernel: reading the keyboard, uptime {} ms",
        time::uptime_ms()
    );
    thread::report_processors();
    info!("{}", Record::Fact(Fact::Settled));

    #[cfg(feature = "crash-probe")]
    if crash_log.is_none() {
        crash::probe(context);
    }

    echo_keystrokes(context)
}

// Drawn here, not by the keyboard producer, because a glyph can cost a scroll.
fn echo_keystrokes(context: &mut ThreadContext) -> ! {
    loop {
        let keystroke = input::read_key(context);
        info!("input: key consumed");
        info!("{}", Record::Fact(Fact::KeyConsumed));
        debug!("key: {:?} {:?}", keystroke.event.key, keystroke.event.state);
        if let Some(character) = keystroke.character {
            dev::with_console(|console| {
                let _ = console.write_char(character);
            });
        }
    }
}
