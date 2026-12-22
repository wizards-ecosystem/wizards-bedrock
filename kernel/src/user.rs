use boot_record::Record;
#[cfg(feature = "selftest")]
use native_abi::witness::behaviour;
use wost::mm::PhysicalAddress;
#[cfg(feature = "selftest")]
use x86_paging::PAGE_SIZE;

#[cfg(feature = "selftest")]
use crate::process::ObservationRef;
use crate::thread;

mod admission;
mod call;
#[cfg(feature = "selftest")]
mod construction;
#[cfg(feature = "selftest")]
mod load;
#[cfg(feature = "selftest")]
mod selftest;

#[cfg(feature = "crash-probe")]
pub(crate) use call::has_called;
#[cfg(feature = "selftest")]
pub(crate) use call::refusals;
pub(crate) use call::{ENTRY_STACK_BYTES, begin, call, cross, go_on, report, reports_pending};
#[cfg(feature = "selftest")]
pub(crate) use construction::{SpawnError, spawn, spawn_in};
#[cfg(feature = "selftest")]
pub(crate) use load::{LoadError, image, keep, plan_image};
#[cfg(feature = "selftest")]
pub(crate) use selftest::{
    spawn_calling, spawn_duplicating, spawn_echoing_calls, spawn_executing_syscall, spawn_faulting,
    spawn_for_bootstrap, spawn_into_the_copy_window, spawn_moving_handles, spawn_probing,
    spawn_probing_the_backdoor, spawn_reading_the_kernel, spawn_refusing_memory,
    spawn_setting_its_thread_base, spawn_waiting_on_the_ring, spawn_with_invalid_return_flags,
    spawn_with_invalid_return_stack,
};

#[cfg(feature = "selftest")]
pub(crate) const CODE: u64 = 0x0000_4000_0000_0000;

#[cfg(feature = "selftest")]
const STACK_BYTES: u64 = PAGE_SIZE;

// The first thread's start: `stack` is its top, under which the entry block is written.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Launch {
    pub(crate) entry: u64,
    pub(crate) stack: u64,
    pub(crate) argument: u64,
    pub(crate) operand: u64,
    pub(crate) bootstrap_handle: u64,
    pub(crate) which: u64,
    pub(crate) root: PhysicalAddress,
    pub(crate) ring: u64,
    pub(crate) data: u64,
    pub(crate) time: u64,
}

#[cfg(feature = "selftest")]
#[derive(Debug)]
pub(crate) struct Spawned {
    pub(crate) thread: u64,
    pub(crate) observation: ObservationRef,
    pub(crate) birth: crate::arena::Local<crate::channel::Endpoint>,
}

// Kept by the program's process for its teardown to turn into the status, once; the process's
// other threads retire on their way back to ring 3.
pub(crate) fn record_ending(ending: Record) {
    let Some(here) = thread::current_process() else {
        return;
    };
    here.record_ending(ending);
    thread::stop_process(here);
}

#[cfg(feature = "selftest")]
pub(crate) fn run(context: &mut thread::ThreadContext) -> Result<Spawned, SpawnError> {
    spawn(context, "user", 0, behaviour::ECHO, 0)
}

pub(crate) fn boot(
    context: &mut thread::ThreadContext,
    loader: Result<&[u8], wost::boot::HandoffError>,
    witness: Result<&[u8], wost::boot::HandoffError>,
    store_grant: Option<crate::nvme::StoreGrant>,
    crash_log: Option<&[u8]>,
) {
    if let Err(reason) = admission::isolation() {
        crate::warn!("user: {reason}");
        if matches!(reason, admission::Refusal::NoInterruptAdmission) {
            crate::info!(
                "{}",
                Record::Fact(boot_record::Fact::RingThreeClosedToInterrupts)
            );
        }
        return;
    }
    let (loader, bytes) = match (loader, witness) {
        (Ok(loader), Ok(witness)) => (loader, witness),
        (Err(reason), _) => {
            crate::warn!("user: no loader module: {reason}");
            return;
        }
        (_, Err(reason)) => {
            crate::warn!("user: no witness module: {reason}");
            return;
        }
    };
    let witness = crate::process::Image {
        name: b"witness.elf",
        bytes,
    };
    match crate::process::spawn_loader(context, loader, &[witness], store_grant, crash_log) {
        Ok(_) => crate::info!("user: started the loader"),
        Err(reason) => crate::warn!("user: loader refused: {reason:?}"),
    }
}
