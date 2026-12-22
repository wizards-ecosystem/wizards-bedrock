use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use guest_cpu::device::Messages;
use native_abi::guest::DeviceFacts;
use native_abi::ring::status;
use pci_config::{Address, Msix};
use world_tree::{NodeRef, WorldState};
use wost::arch::current::pci::{self, MappedBar};
use wost::arch::current::percpu;
use wost::arch::current::vmx::Guest;
use wost::sync::{Leaf, SpinLock, ThreadLock};

use crate::pci::{enumerate, mask_message};
use crate::queue::QueueRef;
use crate::thread::ThreadContext;
use crate::world::registry;
use crate::{info, rank, time, warn};

mod device;

use device::Device;

static DRIVER: ThreadLock<rank::Storage, Driver> = ThreadLock::new(Driver {
    device: None,
    grant: None,
    generation: 0,
});

static LINE: SpinLock<Leaf, Option<Line>> = SpinLock::new(None);
// The generation whose device has a message that no run has taken; zero for none.
static WAITING: AtomicU64 = AtomicU64::new(0);
// The processor that last checked `WAITING` before it entered the guest.
static RUNNER: AtomicUsize = AtomicUsize::new(usize::MAX);

struct Driver {
    device: Option<Device>,
    grant: Option<Grant>,
    generation: u64,
}

struct Grant {
    world: NodeRef,
    generation: u64,
    attached: bool,
}

// What the interrupt handler needs of an attached device.
struct Line {
    function: Address,
    table: MappedBar,
    msix: Msix,
    generation: u64,
    queue: QueueRef,
    messages: Messages,
}

// Takes the first function that qualifies, but none of the `tried` NVMe controllers from which
// storage chose the kernel's own.
pub(crate) fn discover(context: &mut ThreadContext, tried: usize) {
    if wost::arch::current::vmx::supported().is_err() {
        return;
    }
    let mut spare = None;
    let mut storage = 0;
    let _survey = enumerate(|function| {
        storage += usize::from(function.class.is_nvme());
        let was_tried = function.class.is_nvme() && storage <= tried;
        if spare.is_none() && !was_tried {
            spare = Device::claim(context, function);
        }
    });
    if let Some(device) = spare {
        let (vendor, model) = device.identity();
        info!(
            "passthrough: {} {vendor:04x}:{model:04x} is free for a guest",
            device.at()
        );
        DRIVER.lock().device = Some(device);
    }
}

// The caller proved that it may hand devices to `world`.
pub(crate) fn grant(world: NodeRef) -> Result<(u64, u64), u32> {
    let mut driver = DRIVER.lock();
    let (vendor, model) = driver
        .device
        .as_ref()
        .ok_or(status::UNAVAILABLE)?
        .identity();
    if driver.grant.is_some() {
        return Err(status::BUSY);
    }
    if registry::state(world) != Some(WorldState::Live) {
        return Err(status::DEAD);
    }
    let generation = driver.generation.checked_add(1).ok_or(status::LIMIT)?;
    driver.generation = generation;
    driver.grant = Some(Grant {
        world,
        generation,
        attached: false,
    });
    Ok((generation, u64::from(vendor) | u64::from(model) << 16))
}

pub(crate) fn is_granted(world: NodeRef, generation: u64) -> bool {
    DRIVER
        .lock()
        .grant
        .as_ref()
        .is_some_and(|grant| grant.world == world && grant.generation == generation)
}

// The caller populated all RAM of a guest that has not started.
pub(crate) fn attach(
    context: &mut ThreadContext,
    world: NodeRef,
    queue: QueueRef,
    generation: u64,
    guest: &mut Guest,
) -> Result<DeviceFacts, u32> {
    let mut driver = DRIVER.lock();
    let Driver { device, grant, .. } = &mut *driver;
    let grant = grant
        .as_mut()
        .filter(|grant| grant.world == world && grant.generation == generation)
        .ok_or(status::DENIED)?;
    if grant.attached {
        return Err(status::BUSY);
    }
    let device = device.as_mut().ok_or(status::UNAVAILABLE)?;
    let at = device.at();
    if let Err(error) = device.start(context, guest, queue, generation) {
        warn!("passthrough: {at} generation {generation} refused: {error}");
        if !device.stop(guest) {
            quarantine(&mut driver);
        }
        return Err(match error {
            device::Error::Memory => status::NO_MEMORY,
            _ => status::IO,
        });
    }
    grant.attached = true;
    info!("passthrough: {at} generation {generation} attached");
    Ok(device.facts())
}

// The guest never runs again. A device that may still write its memory keeps the frames from use.
pub(crate) fn detach(guest: &mut Guest) {
    if !guest.has_device() {
        return;
    }
    let mut driver = DRIVER.lock();
    let Some(device) = driver.device.as_mut() else {
        return;
    };
    let at = device.at();
    if device.stop(guest) {
        info!("passthrough: {at} retired");
    } else {
        quarantine(&mut driver);
    }
    driver.grant = driver.grant.take().and_then(|grant| {
        (registry::state(grant.world) == Some(WorldState::Live)).then_some(Grant {
            attached: false,
            ..grant
        })
    });
}

// A grant in use ends with its guest.
pub(crate) fn stop_world(world: NodeRef) {
    let _ended = DRIVER
        .lock()
        .grant
        .take_if(|grant| grant.world == world && !grant.attached);
}

fn quarantine(driver: &mut Driver) {
    if let Some(device) = driver.device.take() {
        warn!("passthrough: {} is out of use", device.at());
        device.quarantine();
    }
}

pub(crate) fn message_waits(generation: u64) -> bool {
    WAITING.load(Ordering::SeqCst) == generation
}

// Called with interrupts off before each entry of a guest that owns the device, so a message that
// comes later finds this processor in `RUNNER` and ends the stay.
pub(crate) fn take_message() -> bool {
    RUNNER.store(percpu::processor(), Ordering::SeqCst);
    if WAITING.swap(0, Ordering::SeqCst) == 0 {
        return false;
    }
    if let Some(line) = LINE.lock_leaf().as_mut() {
        line.messages.take();
        let _unmasked = mask_message(&mut line.table, line.msix, 0, false);
    }
    true
}

// The vector stays masked until a run takes the message; the device keeps a later one pending.
pub(crate) fn on_interrupt() {
    let (queue, forger) = {
        let mut line = LINE.lock_leaf();
        let Some(line) = line.as_mut() else {
            return;
        };
        let masked = mask_message(&mut line.table, line.msix, 0, true).is_some();
        let honest = line.messages.admit(time::now_ns());
        WAITING.store(line.generation, Ordering::SeqCst);
        let forged = !masked || !honest;
        (line.queue, forged.then_some(line.function))
    };
    if let Some(function) = forger {
        pci::revoke_bus_master(function);
    }
    let runner = RUNNER.load(Ordering::SeqCst);
    if runner != percpu::processor() {
        percpu::send_reschedule(runner);
    }
    queue.signal_device_completion();
}
