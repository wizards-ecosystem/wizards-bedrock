use core::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use boot_record::{Exit, Record};
use native_abi::Call;
use native_abi::entry::{self, offset};
use native_abi::error::{EINVAL, ENOSYS};
use native_abi::replay::{self, Kind};
use native_abi::ring::status;
use wost::arch::current::interrupt::UserRegisters;
use wost::arch::current::task;
use wost::arch::current::vmx::Start;
use wost::arch::current::{cpu, usercopy, xstate};

use crate::handle::TableRef;
use crate::process::ProcessRef;
use crate::queue::{self, Exchange, Queue, QueueRef};
use crate::virtio_pci::driver::{BLOCK, SEQUENCE_MASK};
use crate::world::{Recording, recording, registry};
use crate::{guest, info, thread, warn};

pub(crate) const ENTRY_STACK_BYTES: u64 = (entry::BYTES as u64 + 15) & !15;

static REFUSED_CALLS: AtomicUsize = AtomicUsize::new(0);

static LAST_REFUSED: AtomicUsize = AtomicUsize::new(0);

// One warning per boot, so a looping program cannot flood the console.
static REPORTED: AtomicBool = AtomicBool::new(false);

static EXECUTED: AtomicBool = AtomicBool::new(false);
static EXECUTION_REPORTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn reports_pending() -> bool {
    (EXECUTED.load(Ordering::Acquire) && !EXECUTION_REPORTED.load(Ordering::Acquire))
        || (REFUSED_CALLS.load(Ordering::Acquire) != 0 && !REPORTED.load(Ordering::Acquire))
}

#[cfg(feature = "crash-probe")]
pub(crate) fn has_called() -> bool {
    EXECUTED.load(Ordering::Acquire)
}

pub(crate) fn report() {
    if EXECUTED.load(Ordering::Acquire) && !EXECUTION_REPORTED.swap(true, Ordering::AcqRel) {
        info!("user: ring 3 call observed");
    }
    let refused = REFUSED_CALLS.load(Ordering::Acquire);
    if refused != 0 && !REPORTED.swap(true, Ordering::AcqRel) {
        let number = LAST_REFUSED.load(Ordering::Acquire);
        warn!("user: refused {refused} call(s), last was {number:#x}");
    }
}

#[cfg(feature = "selftest")]
pub(crate) fn refusals() -> (usize, usize) {
    (
        REFUSED_CALLS.load(Ordering::Acquire),
        LAST_REFUSED.load(Ordering::Acquire),
    )
}

// The calling thread's own context: it may allocate, block and be preempted.
pub(crate) fn call(context: &mut thread::ThreadContext, registers: &mut UserRegisters<'_>) {
    EXECUTED.store(true, Ordering::Release);
    let call = Call::decode(registers.rax());
    match Recording::current() {
        None => dispatch(context, registers, call),
        Some(recording) => recorded(context, registers, call, recording),
    }
}

// The log holds all this call tells the world before ring 3 runs again.
fn recorded(
    context: &mut thread::ThreadContext,
    registers: &mut UserRegisters<'_>,
    call: Call,
    recording: Recording,
) {
    if !recording::admits_call(call) {
        registers.set_return(status_or_value(Err(status::DENIED)));
        return;
    }
    // Neither returns, and the process's teardown writes the ending.
    if matches!(call, Call::Exit | Call::ThreadExit) {
        recording.await_ending(context);
        return dispatch(context, registers, call);
    }
    let Some(clock) =
        thread::current_process().and_then(|process| registry::clock(process.world()))
    else {
        return;
    };
    // Refused only in a dying world, whose thread retires on its way back.
    if !recording.turn(context, clock) {
        return;
    }
    let exchange = matches!(call, Call::Call | Call::Receive | Call::ReplyReceive)
        .then(|| exchange(call, registers));
    dispatch(context, registers, call);
    let ring = authority_of().and_then(|(here, _)| here.hold());
    let inbound = exchange
        .zip(ring.as_ref())
        .and_then(|(exchange, ring)| ring.exchanged(exchange, registers.rax()));
    let answer = replay::pair(call.number(), registers.rax());
    recording.record(Kind::Return, &answer, inbound);
    recording.commit();
}

fn dispatch(context: &mut thread::ThreadContext, registers: &mut UserRegisters<'_>, call: Call) {
    match call {
        Call::Exit => {
            super::record_ending(Record::Exit(Exit {
                status: registers.rdi(),
            }));
            thread::retire(context)
        }
        Call::ThreadExit => {
            thread::note_exit(registers.rdi());
            thread::retire(context)
        }
        Call::Call | Call::Receive | Call::ReplyReceive => {
            let exchange = exchange(call, registers);
            let right = registers.rdi();
            let answer = synchronous(|queue, authority| match call {
                Call::Call => queue.call_and_wait(context, authority, exchange),
                Call::Receive => queue.receive(context, authority, exchange),
                _ => queue.reply_receive(context, authority, right, exchange),
            });
            registers.set_return(answer);
        }
        Call::RingEnter => registers.set_return(serve_ring(context)),
        Call::Checkpoint => {
            let result = crate::world::checkpoint(context, registers);
            registers.set_return(status_or_value(result));
        }
        Call::RingWait => registers.set_return(wait_ring(context, registers.rdi() as u32)),
        Call::Uptime => registers.set_return(
            thread::current_process()
                .and_then(|process| registry::clock(process.world()))
                .map_or(ENOSYS, crate::timepage::WorldClock::now_ns),
        ),
        Call::BlockNotify => {
            let answer = caller_process().and_then(|process| {
                BLOCK
                    .notify(process, registers.rdi(), registers.rsi() as usize)
                    .map(|sequence| sequence & SEQUENCE_MASK)
            });
            registers.set_return(status_or_value(answer));
        }
        Call::BlockWait => {
            let answer = caller_process().and_then(|process| {
                BLOCK.wait(
                    context,
                    process,
                    registers.rdi(),
                    registers.rsi() as usize,
                    registers.rdx(),
                    registers.r10(),
                )
            });
            registers.set_return(status_or_value(answer));
        }
        Call::NetworkNotify => {
            let answer = queue::notify_network(context, registers.rdi(), registers.rsi());
            registers.set_return(status_or_value(answer));
        }
        Call::NetworkWait => {
            let answer =
                queue::wait_network(context, registers.rdi(), registers.rsi(), registers.rdx());
            registers.set_return(status_or_value(answer));
        }
        Call::NvmeReadBatch => {
            let answer = caller_process().and_then(|process| {
                crate::nvme_driver::read(
                    process,
                    registers.rdi(),
                    registers.rsi() as usize,
                    registers.rdx(),
                )
            });
            registers.set_return(status_or_value(answer));
        }
        Call::E1000eNotify => {
            let answer =
                queue::e1000e_notify(context, registers.rdi(), registers.rsi(), registers.rdx());
            registers.set_return(status_or_value(answer));
        }
        Call::EventWait => {
            let answer = caller_process()
                .and_then(|process| process.event_wait(context, registers.rdi(), registers.rsi()));
            registers.set_return(status_or_value(answer));
        }
        Call::EventSignal => {
            registers.set_return(status_or_value(
                caller_process().and_then(ProcessRef::event_signal),
            ));
        }
        Call::EventRaise => registers.set_return(status_or_value(queue::raise_event(
            context,
            registers.rdi(),
        ))),
        Call::E1000eExchange => {
            let answer = queue::e1000e_exchange(
                context,
                registers.rdi(),
                registers.rsi(),
                registers.rdx(),
                registers.r10(),
            );
            registers.set_return(status_or_value(answer));
        }
        Call::E1000eWait => {
            let answer =
                queue::e1000e_wait(context, registers.rdi(), registers.rsi(), registers.rdx());
            registers.set_return(status_or_value(answer));
        }
        Call::ThreadBase => {
            // Refused, not faulted: `wrmsr` of a non-canonical base is a `#GP` in kernel context.
            let answer = if task::set_thread_base(registers.rdi()) {
                0
            } else {
                EINVAL
            };
            registers.set_return(answer);
        }
        Call::GuestStart => {
            let start = Start {
                rip: registers.rsi(),
                rsi: registers.rdx(),
                cr3: registers.r10(),
                gdt_base: registers.r8(),
            };
            let answer = caller_process()
                .and_then(|process| guest::start(context, process, registers.rdi(), start));
            registers.set_return(status_or_value(answer));
        }
        Call::GuestRun => {
            let answer = caller_process().and_then(|process| {
                guest::run(
                    context,
                    process,
                    registers.rdi(),
                    registers.rsi(),
                    registers.rdx(),
                )
            });
            registers.set_return(status_or_value(answer));
        }
        Call::GuestAttach => {
            let answer = caller_process().and_then(|process| {
                guest::attach(
                    context,
                    process,
                    registers.rdi(),
                    registers.rsi(),
                    registers.rdx(),
                )
            });
            registers.set_return(status_or_value(answer));
        }
        Call::GuestRead | Call::GuestWrite => {
            let copy = if call == Call::GuestRead {
                guest::read
            } else {
                guest::write
            };
            let answer = caller_process().and_then(|process| {
                copy(
                    context,
                    process,
                    registers.rdi(),
                    registers.rsi(),
                    (registers.rdx(), registers.r10()),
                )
            });
            registers.set_return(status_or_value(answer));
        }
        Call::Unknown(number) => {
            // Answered, so a program can tell a wrong call from a dropped one.
            registers.set_return(ENOSYS);
            // Counted, and reported once by the idle thread, so a looping program cannot flood.
            REFUSED_CALLS.fetch_add(1, Ordering::Relaxed);
            LAST_REFUSED.store(number as usize, Ordering::Relaxed);
        }
    }
}

fn caller_process() -> Result<ProcessRef, u32> {
    thread::current_process().ok_or(status::DENIED)
}

fn status_or_value(answer: Result<u64, u32>) -> u64 {
    answer.unwrap_or_else(|status| (-i64::from(status)) as u64)
}

fn serve_ring(context: &mut thread::ThreadContext) -> u64 {
    // Copied out before serving: `serve` takes locks that `lock_leaf` forbids under `BOOTSTRAPS`.
    let Some((here, table)) = authority_of() else {
        return ENOSYS;
    };
    let Some(ring) = here.hold() else {
        return ENOSYS;
    };

    // Ring 3's claim of what it reaped, read once and bounded inside.
    ring.reap_up_to(ring.completion_head());
    let before = ring.served_count();
    // Due work completes before admission, so it never costs a new submission its slot.
    ring.expire(|| ring.decision_ns());
    ring.serve(context, here, table);
    ring.served_since(before) as u64
}

// `ReplyReceive` names its reply right first.
const fn exchange(call: Call, registers: &UserRegisters<'_>) -> Exchange {
    match call {
        Call::ReplyReceive => Exchange {
            endpoint: registers.rsi(),
            buffer: registers.rdx(),
            at: registers.r10(),
            deadline: registers.r8(),
        },
        _ => Exchange {
            endpoint: registers.rdi(),
            buffer: registers.rsi(),
            at: registers.rdx(),
            deadline: registers.r10(),
        },
    }
}

// A ring status in `rax`, or `-ENOSYS` for a thread with no process.
fn synchronous(serve: impl FnOnce(&Queue, (QueueRef, TableRef)) -> u32) -> u64 {
    let Some((here, table)) = authority_of() else {
        return ENOSYS;
    };
    let Some(ring) = here.hold() else {
        return ENOSYS;
    };
    u64::from(serve(&ring, (here, table)))
}

fn authority_of() -> Option<(QueueRef, TableRef)> {
    let (_, process) = thread::current_process()?.hold()?;
    let objects = process.objects();
    Some((objects.ring, objects.table))
}

fn wait_ring(context: &mut thread::ThreadContext, seen: u32) -> u64 {
    let Some((here, table)) = authority_of() else {
        return ENOSYS;
    };
    let Some(ring) = here.hold() else {
        return ENOSYS;
    };

    ring.wait(context, here, table, seen) as u64
}

// A thread a program created starts with its argument in `rdi` and no entry block.
pub(crate) fn begin(context: &mut thread::ThreadContext, _: usize) {
    let Some(start) = thread::current_start() else {
        thread::retire(context);
    };
    enter(context, start)
}

// How a world whose log goes on from a snapshot of its checkpoint leaves that checkpoint, whether it
// was captured there or is a clone of the capture. No register the snapshot lacks carries a value.
pub(crate) fn go_on(context: &mut thread::ThreadContext, start: thread::Start) -> ! {
    if let Some(recording) = Recording::current() {
        let answer = replay::pair(Call::Checkpoint.number(), 0);
        recording.record(Kind::Return, &answer, None);
        recording.commit();
    }
    xstate::reset();
    enter(context, start)
}

fn enter(context: &mut thread::ThreadContext, start: thread::Start) -> ! {
    let Some((world, process)) = thread::current_process().and_then(ProcessRef::hold) else {
        thread::retire(context);
    };
    let root = process.launch().root;
    let ready =
        cpu::page_table_base() == root && crate::interrupts::maskable_interrupts_are_ready();
    let writable = ready && process.write_private(context, start.stack - 8);
    drop(process);
    drop(world);
    // Checked, not assumed: a missed switch would run the thread on another program's tables.
    if !ready {
        thread::retire(context);
    }
    if !writable {
        warn!("user: a created thread's stack refused writable admission");
        thread::retire(context);
    }
    thread::prepare_user_return(context);
    let refused = task::enter_user(context, start.entry, start.stack, start.argument);
    warn!("user: a created thread was refused entry to ring 3: {refused}");
    thread::retire(context);
}

// The switch that scheduled this thread already set `RSP0` and installed its tables.
pub(crate) fn cross(context: &mut thread::ThreadContext, _: usize) {
    let Some((world, process)) = thread::current_process().and_then(ProcessRef::hold) else {
        warn!(
            "user: thread {:#x} has no program to run",
            thread::current_id()
        );
        thread::retire(context);
    };
    let launch = process.launch();
    let which = launch.which;
    let installed = cpu::page_table_base() == launch.root;
    let top = launch.stack - ENTRY_STACK_BYTES;
    let writable =
        installed && process.write_private(context, top) && process.write_private(context, top - 8);
    drop(process);
    drop(world);

    // Checked, not assumed: a missed switch would put one program's argument on another's stack.
    if !installed {
        warn!("user {which}: running on tables that are not its own");
        thread::retire(context);
    }

    if !writable {
        warn!("user {which}: the entry stack refused writable admission");
        thread::retire(context);
    }
    if usercopy::copy_to_user(top + offset::VERSION as u64, &entry::VERSION.to_le_bytes()).is_err()
        || usercopy::copy_to_user(
            top + offset::ARGUMENT as u64,
            &launch.argument.to_le_bytes(),
        )
        .is_err()
        || usercopy::copy_to_user(
            top + offset::BOOTSTRAP_HANDLE as u64,
            &launch.bootstrap_handle.to_le_bytes(),
        )
        .is_err()
        || usercopy::copy_to_user(top + offset::OPERAND as u64, &launch.operand.to_le_bytes())
            .is_err()
        || usercopy::copy_to_user(top + offset::RING as u64, &launch.ring.to_le_bytes()).is_err()
        || usercopy::copy_to_user(top + offset::BUFFER as u64, &launch.data.to_le_bytes()).is_err()
        || usercopy::copy_to_user(top + offset::TIME as u64, &launch.time.to_le_bytes()).is_err()
    {
        warn!("user {which}: could not write its entry block");
        thread::retire(context);
    }

    info!(
        "user {which}: entering ring 3 at {:#x} with {} on {:#x}",
        launch.entry, launch.argument, launch.root
    );
    if !crate::interrupts::maskable_interrupts_are_ready() {
        warn!("user {which}: maskable interrupts are not admitted");
        thread::retire(context);
    }
    thread::prepare_user_return(context);
    let refused = task::enter_user(context, launch.entry, top, launch.argument);
    warn!("user {which}: refused entry to ring 3: {refused}");
    thread::retire(context);
}
