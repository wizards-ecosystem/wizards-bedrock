use core::fmt;
#[cfg(feature = "selftest")]
use core::sync::atomic::Ordering;

use boot_record::Fault;
use trap_cause::TrapCause;
use wost::arch::current::apic;
use wost::arch::current::cpu;
use wost::arch::current::interrupt::{self, TrapExit, TrapFrame, UserEntry, UserRegisters};
use wost::arch::current::paging;
use wost::arch::current::usercopy;

use super::vector;
use crate::thread::{self, ThreadContext};
use crate::trace::{self, Kind};
use crate::world::tally::{self, Count};

#[cfg(feature = "selftest")]
mod selftest;

#[cfg(feature = "selftest")]
use selftest::{
    LAST_INVALID_USER_RETURN, LAST_USER_FAULT, USER_COPY_RECOVERIES, observe_syscall_entry,
};
#[cfg(feature = "selftest")]
pub(crate) use selftest::{
    Record, last_invalid_user_return, last_syscall, last_user_fault,
    smap_survived_the_last_syscall, user_copy_recoveries,
};

static HANDLERS: interrupt::Handlers = interrupt::Handlers::new(
    on_trap,
    on_user_call,
    on_user_entry,
    refuse_invalid_user_return,
    on_slow_flush,
);

pub(crate) fn init() {
    interrupt::init(&HANDLERS, Some(vector::SYSCALL));
}

// Recorded here because interrupts are still off.
fn on_user_call(number: u64) {
    trace::record_as(thread::current(), Kind::Call, number, 0);
}

fn on_user_entry(context: &mut ThreadContext, registers: &mut UserRegisters<'_>, entry: UserEntry) {
    if let Some(thread) = thread::current() {
        let count = match entry {
            UserEntry::Call => Count::Calls,
            UserEntry::Fault(..) => Count::Faults,
            UserEntry::Interrupted => Count::Interrupts,
        };
        tally::add(thread.world(), count, 1);
    }
    if let UserEntry::Fault(_, address) = entry {
        let cause = u64::from(registers.vector()) | registers.error_code() << u32::BITS;
        trace::record(Kind::Fault, cause, address);
    }
    match entry {
        UserEntry::Call => {
            #[cfg(feature = "selftest")]
            observe_syscall_entry(registers);
            crate::user::call(context, registers);
        }
        UserEntry::Fault(TrapCause::Fault(trap_cause::Fault::PageFault(fault)), address)
            if fault.user_write_protection()
                && thread::current_process()
                    .and_then(crate::process::ProcessRef::hold)
                    .is_some_and(|(_, process)| process.write_private(context, address)) => {}
        UserEntry::Fault(_, address) => {
            if crate::world::current_is_dying() {
                thread::retire(context);
            }
            #[cfg(feature = "selftest")]
            LAST_USER_FAULT.record(registers);
            if let Some(recording) = crate::world::Recording::current() {
                recording.await_ending(context);
            }
            crate::user::record_ending(boot_record::Record::Fault(Fault {
                vector: u64::from(registers.vector()),
                error: registers.error_code(),
                address,
                rip: registers.instruction_pointer(),
            }));
            thread::retire(context)
        }
        UserEntry::Interrupted => thread::preempt(context),
    }
    thread::prepare_user_return(context);
}

fn on_slow_flush(waiting_for: u64) {
    trace::record(Kind::SlowFlush, waiting_for, 0);
}

fn refuse_invalid_user_return(
    context: &mut ThreadContext,
    registers: &UserRegisters<'_>,
    _: interrupt::UserReturnError,
) -> ! {
    #[cfg(feature = "selftest")]
    LAST_INVALID_USER_RETURN.record(registers);
    let _ = registers;
    thread::retire(context)
}

// Nothing here logs: a fault may arrive under a held lock, and the console lock could deadlock.
fn on_trap(frame: &TrapFrame) -> TrapExit {
    let cause = TrapCause::decode(frame.vector(), frame.error_code());
    // Only a maskable vector records here, which no record in progress on this processor admits.
    if let TrapCause::Interrupt(vector) = cause {
        let from_user = frame.is_from_user().into();
        trace::record_as(thread::current(), Kind::Interrupt, vector.into(), from_user);
    }
    match cause {
        TrapCause::Fault(trap_cause::Fault::Breakpoint) => TrapExit::resume(),

        TrapCause::Interrupt(raw) if raw == vector::TIMER.get() => {
            // Dismissed before any switch, or the APIC would hold the timer's class until EOI.
            let eoi = claim_eoi(frame, vector::TIMER);
            crate::time::on_expiry();
            dismiss(eoi);
            thread::reschedule(frame)
        }

        TrapCause::Interrupt(raw) if raw == vector::RESCHEDULE.get() => {
            let eoi = claim_eoi(frame, vector::RESCHEDULE);
            dismiss(eoi);
            thread::reschedule(frame)
        }

        TrapCause::Interrupt(raw) if raw == vector::VIRTIO_BLOCK.get() => {
            dismiss(claim_eoi(frame, vector::VIRTIO_BLOCK));
            crate::virtio_pci::driver::BLOCK.on_interrupt();
            TrapExit::resume()
        }

        TrapCause::Interrupt(raw) if raw == vector::VIRTIO_NETWORK.get() => {
            dismiss(claim_eoi(frame, vector::VIRTIO_NETWORK));
            crate::virtio_pci::driver::NETWORK.on_interrupt();
            TrapExit::resume()
        }

        TrapCause::Interrupt(raw) if raw == vector::E1000E.get() => {
            dismiss(claim_eoi(frame, vector::E1000E));
            crate::e1000e::on_interrupt();
            TrapExit::resume()
        }

        TrapCause::Interrupt(raw) if raw == vector::PASSTHROUGH.get() => {
            dismiss(claim_eoi(frame, vector::PASSTHROUGH));
            crate::passthrough::on_interrupt();
            TrapExit::resume()
        }

        // A spurious interrupt sets no in-service bit, so an EOI would retire a real one beneath.
        TrapCause::Interrupt(raw) if raw == vector::SPURIOUS.get() => TrapExit::resume(),

        TrapCause::Interrupt(raw) if raw == vector::ERROR.get() => panic!(
            "local apic error {:#x} at {:#018x}",
            apic::error_status(),
            frame.instruction_pointer()
        ),

        TrapCause::Fault(trap_cause::Fault::PageFault(_)) if paging::stale_kernel_write(frame) => {
            TrapExit::resume()
        }

        TrapCause::Fault(trap_cause::Fault::PageFault(fault))
            if usercopy::recover(frame, fault) =>
        {
            #[cfg(feature = "selftest")]
            USER_COPY_RECOVERIES.fetch_add(1, Ordering::Relaxed);
            TrapExit::resume()
        }

        _ => panic!("{}", Report { frame, cause }),
    }
}

fn claim_eoi(frame: &TrapFrame, vector: x86_apic::vector::InterruptVector) -> apic::EoiToken<'_> {
    let Some(token) = apic::claim_eoi(frame, vector) else {
        panic!(
            "vector {:#x} has no matching APIC in-service authority",
            vector.get()
        );
    };
    token
}

fn dismiss(token: apic::EoiToken<'_>) {
    assert!(
        apic::end_of_interrupt(token).is_ok(),
        "APIC in-service authority changed before dismissal"
    );
}

#[derive(Debug)]
struct Report<'frame> {
    frame: &'frame TrapFrame,
    cause: TrapCause,
}

impl fmt::Display for Report<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let frame = self.frame;
        let name = self.cause.name();
        let vector = self.cause.vector();

        write!(
            formatter,
            "{} (vector {}, error {:#x}) at {:#018x}, cs {:#x}, flags {:#x}, rsp {:#018x}",
            name,
            vector,
            frame.error_code(),
            frame.instruction_pointer(),
            frame.code_selector(),
            frame.flags(),
            frame.stack_pointer(),
        )?;

        if let TrapCause::Fault(trap_cause::Fault::PageFault(fault)) = self.cause {
            write!(
                formatter,
                ", faulting address {:#018x}: {fault:?}",
                cpu::faulting_address()
            )?;
        }

        Ok(())
    }
}
