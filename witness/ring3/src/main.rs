#![no_std]
#![no_main]
// Denied, since `forbid` would refuse the `#[allow(unsafe_code)]` glue `witness_rt::entry!` expands.
#![deny(unsafe_code)]

mod block_driver;
mod boot_directory;
mod boot_program;
mod checkpoint;
mod crash_log;
mod e1000e;
mod ebpf;
mod event;
mod event_raise;
mod extension_load;
mod handoff;
mod metrics;
mod nested_ipc;
mod network;
mod nvme_driver;
mod packet;
mod policed;
mod private_page;
mod queue_pages;
mod recorded;
mod recording;
mod spawn;
mod stored_image;
mod supervisor;
mod terminal;
mod tmpfs;
mod trace;
mod worlds;

use core::sync::atomic::{AtomicU64, Ordering};

use native_abi::ring::{Completion, Opcode, Submission, flags, status};
use native_abi::witness::behaviour::{
    BACKDOOR, CALL_ECHO, CALLS, CHANNELS, DUPLICATE, ECHO, FAULT, INVALID_RETURN_FLAGS,
    INVALID_RETURN_STACK, MEMORY, PROBE, READ_COUNTER, READ_KERNEL, RING_WAIT, SERVED, SYSCALL,
    THREAD_BASE,
};
use native_abi::witness::calls::SERVER;
use native_abi::witness::channels::READER;
use native_abi::witness::{self, AGREED, DRAWN};
use native_abi::{Call, Rights, error, limits, message, timepage};
use witness_rt::{Data, Entry, Ring, fault_with};

witness_rt::entry!(behave);

witness_rt::thread_entry!(serve_synchronously);

const UNSERVED: Call = Call::Unknown(witness::UNSERVED_CALL);

const TOKEN: u32 = 0x1234;

const ECHOED: u64 = 0x00C0_FFEE;

const TIMER_NS: u64 = 1_000_000;

const KERNEL_HALF: u64 = 0xffff_8000_0000_0000;

const NONCANONICAL: u64 = 0x0000_8000_0000_0000;

// Read back through `fs:0` once the thread base names it.
static THREAD_MARK: u64 = 0x5EED_BA5E_0000_0011;

// The exit status names the first answer that was wrong; 0 is agreement.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Failure {
    EntryVersion = 1,
    UnknownBehaviour = 2,
    RingTaken = 3,
    RingVersion = 4,
    NotServed = 5,
    NoCompletion = 6,
    Refused = 7,
    WrongValue = 8,
    Unanswered = 9,
    IdleWait = 11,
    TimerServedEarly = 12,
    NotWoken = 13,
    BaseRefused = 14,
    BaseUnread = 15,
    BadBaseAccepted = 16,
    BaseMoved = 17,
    MemoryAnswer = 18,
    ChannelAnswer = 19,
    WrittenTooFew = 20,
    RefusedHandleLost = 21,
    MessageOutOfOrder = 22,
    MovedHandleLost = 23,
    ReadNotReady = 24,
    DataTaken = 25,
    PaidUnasked = 26,
    UnpaidLost = 27,
    CopyLost = 28,
    DeadAnswer = 29,
    NotKilled = 30,
    EchoLost = 31,
    SpentReplyAccepted = 32,
    NotAbandoned = 33,
    QueuedCallNotClosed = 34,
    Imprecise = 35,
    NotDrawn = 36,
    EndpointDuplicated = 37,
    NotTimedOut = 38,
    SyncEchoLost = 39,
    ThreadRefused = 40,
    LentLost = 41,
    NotRevoked = 42,
}

fn behave(entry: &Entry) -> u64 {
    if entry.argument() == witness::behaviour::CHECKPOINT {
        return match checkpoint::run(entry) {
            Ok(status) => status,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::PRIVATE_PAGE {
        return match private_page::run(entry) {
            Ok(()) => AGREED,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::EVENT_RAISER {
        return match event_raise::run(entry) {
            Ok(()) => AGREED,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::POLICED {
        return match policed::run(entry) {
            Ok(()) => AGREED,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::RECORDED {
        return match recorded::run(entry) {
            Ok(()) => AGREED,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::METERED {
        return match metrics::run(entry) {
            Ok(()) => AGREED,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::TRACE_EXPORTER {
        return match trace::run(entry) {
            Ok(()) => AGREED,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::STORED_IMAGE {
        return match stored_image::run(entry) {
            Ok(()) => AGREED,
            Err(failure) => failure.exit_status(),
        };
    }
    if matches!(
        entry.argument(),
        witness::behaviour::BLOCK_PENDING
            | witness::behaviour::BLOCK_REPLAY
            | witness::behaviour::BLOCK_BENCH
    ) {
        return match block_driver::run(entry) {
            Ok(status) => status,
            Err(failure) => failure.exit_status(),
        };
    }
    if matches!(
        entry.argument(),
        witness::behaviour::HANDOFF_SOURCE | witness::behaviour::HANDOFF_SUCCESSOR
    ) {
        return match handoff::run(entry) {
            Ok(()) => AGREED,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::TMPFS {
        return match tmpfs::run(entry) {
            Ok(()) => AGREED,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::NVME_DRIVER {
        return match nvme_driver::run(entry) {
            Ok(status) => status,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::E1000E {
        return match e1000e::run(entry) {
            Ok(status) => status,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::NETWORK {
        return match network::run(entry) {
            Ok(status) => status,
            Err(failure) => failure.exit_status(),
        };
    }
    if entry.argument() == witness::behaviour::TERMINAL {
        return match terminal::run(entry) {
            Ok(()) => AGREED,
            Err(failure) => failure.exit_status(),
        };
    }
    if matches!(
        entry.argument(),
        witness::behaviour::SUPERVISOR
            | witness::behaviour::SUPERVISOR_BLOCK_BENCH
            | witness::behaviour::SUPERVISOR_E1000E
            | witness::behaviour::SUPERVISOR_NVME
            | witness::behaviour::SUPERVISOR_NETWORK
            | witness::behaviour::SUPERVISOR_NET_BENCH
    ) {
        return match supervisor::run(entry) {
            Ok(code) => code,
            Err(failure) => failure.exit_status(),
        };
    }
    match run(entry) {
        Ok(()) => AGREED,
        Err(failure) => failure as u64,
    }
}

fn run(entry: &Entry) -> Result<(), Failure> {
    if entry.version() != native_abi::entry::VERSION {
        return Err(Failure::EntryVersion);
    }
    // A negative argument is a kernel address to jump to from ring 3.
    if entry.argument().cast_signed() < 0 {
        witness_rt::jump_to_kernel(entry.argument());
    }
    match entry.argument() {
        ECHO => echo(entry),
        FAULT => fault_with(FAULT),
        PROBE => probe(),
        DUPLICATE => duplicate(entry),
        INVALID_RETURN_STACK => witness_rt::enter_with_noncanonical_stack(UNSERVED),
        INVALID_RETURN_FLAGS => witness_rt::enter_with_nested_task(UNSERVED),
        READ_COUNTER => witness_rt::read_counter_with(READ_COUNTER),
        READ_KERNEL => witness_rt::read_kernel(entry.operand()),
        RING_WAIT => ring_wait(entry),
        THREAD_BASE => thread_base(),
        SYSCALL => witness_rt::execute_syscall(SYSCALL),
        MEMORY => memory(entry),
        BACKDOOR => witness_rt::probe_backdoor(),
        CHANNELS => channels(entry),
        CALLS => calls(entry),
        CALL_ECHO => call_echo(entry),
        SERVED => served(entry),
        _ => Err(Failure::UnknownBehaviour),
    }
}

// Upper bound on `Uptime` calls while world time is still 0 at the precision the operand names.
const UPTIME_POLLS: u32 = 1_000_000;

// The page and `Uptime` keep the world's precision, and the exit carries one draw of its stream.
fn served(entry: &Entry) -> Result<(), Failure> {
    let precision = entry.operand();
    if witness_rt::time_word(entry, timepage::constants::PRECISION_NS) != precision {
        return Err(Failure::Imprecise);
    }
    let mut ring = Session::open(entry)?;
    let mut uptime = 0;
    for _ in 0..UPTIME_POLLS {
        uptime = ring
            .expect(Submission::simple(Opcode::Uptime, TOKEN, 0), status::OK)?
            .value;
        if uptime != 0 {
            break;
        }
    }
    if uptime == 0 || !uptime.is_multiple_of(precision) {
        return Err(Failure::Imprecise);
    }
    let draw = Submission {
        length: 8,
        ..Submission::simple(Opcode::Random, TOKEN, 0)
    };
    if ring.expect(draw, status::OK)?.value != 8 {
        return Err(Failure::NotDrawn);
    }
    let data = Data::take(entry).ok_or(Failure::DataTaken)?;
    let mut bytes = [0u8; 8];
    data.read(0, &mut bytes);
    witness_rt::exit(u64::from_le_bytes(bytes) | DRAWN)
}

// An unserved call is answered, not dropped, and the program keeps running.
fn probe() -> Result<(), Failure> {
    if witness_rt::call(UNSERVED, 0) != error::ENOSYS {
        return Err(Failure::Unanswered);
    }
    Ok(())
}

fn echo(entry: &Entry) -> Result<(), Failure> {
    let completion = exchange(entry, Submission::simple(Opcode::Echo, TOKEN, ECHOED))?;
    if completion.value != ECHOED {
        return Err(Failure::WrongValue);
    }
    Ok(())
}

// The entry block, not the image, names the bootstrap endpoint: the duplicate resolves it and is
// refused, since an endpoint has one handle.
fn duplicate(entry: &Entry) -> Result<(), Failure> {
    let mut ring = Session::open(entry)?;
    ring.expect(
        duplicate_as(entry.bootstrap_handle(), Rights::READ),
        status::DENIED,
    )
    .map_err(|_| Failure::WrongValue)?;
    Ok(())
}

// Idle, the wait returns at once; with a timer in flight it sleeps until that timer completes.
fn ring_wait(entry: &Entry) -> Result<(), Failure> {
    // The notification precedes registration. An expired deadline cannot hide the change.
    let first = event::wait(0, 0);
    let next = event::signal();
    if first != 1
        || next != first + 1
        || event::wait(first, 0) != next
        || event::wait(next, 0) != (-i64::from(status::TIMED_OUT)) as u64
    {
        return Err(Failure::WrongValue);
    }
    if witness_rt::call(Call::RingWait, 0) != 0 {
        return Err(Failure::IdleWait);
    }
    let mut ring = open_ring(entry)?;
    ring.submit(0, Submission::simple(Opcode::Timer, TOKEN, TIMER_NS));
    ring.publish_submission_tail(1);
    if witness_rt::call(Call::RingEnter, 0) != 0 {
        return Err(Failure::TimerServedEarly);
    }
    if witness_rt::call(Call::RingWait, 0) != 1 {
        return Err(Failure::NotWoken);
    }
    let completion = completed(&mut ring)?;
    if completion.value == 0 {
        return Err(Failure::WrongValue);
    }
    Ok(())
}

// A user base is taken; a kernel-half or noncanonical one is refused and leaves the base alone.
fn thread_base() -> Result<(), Failure> {
    if witness_rt::set_thread_base(&THREAD_MARK) != 0 {
        return Err(Failure::BaseRefused);
    }
    if witness_rt::thread_word() != THREAD_MARK {
        return Err(Failure::BaseUnread);
    }
    for refused in [KERNEL_HALF, NONCANONICAL] {
        if witness_rt::call(Call::ThreadBase, refused) != error::EINVAL {
            return Err(Failure::BadBaseAccepted);
        }
    }
    if witness_rt::thread_word() != THREAD_MARK {
        return Err(Failure::BaseMoved);
    }
    Ok(())
}

// Each refusal names its rule, and only a seal turns the object's one handle into another.
fn memory(entry: &Entry) -> Result<(), Failure> {
    let mut ring = Session::open(entry)?;
    let sealable = ring.expect(create(0), status::OK)?.value;
    let shareable = ring.expect(create(flags::SHAREABLE), status::OK)?.value;
    ring.expect(map(shareable, flags::MAP_WRITE), status::OK)?;
    let mut mapped_data = Data::mapped(MAPPED_AT);
    for base in (0..1024).step_by(64) {
        let pattern: [u8; 64] = core::array::from_fn(|index| (base + index) as u8);
        mapped_data.write(base, &pattern);
    }
    let overlapping = Submission {
        handle: shareable,
        second: shareable,
        argument: 0,
        offset: 1,
        length: 1024,
        ..Submission::simple(Opcode::MemoryCopy, TOKEN, 0)
    };
    ring.expect(overlapping, status::OK)?;
    check_overlap(&mapped_data, 1)?;
    ring.expect(
        Submission {
            argument: 1,
            offset: 0,
            ..overlapping
        },
        status::OK,
    )?;
    check_overlap(&mapped_data, 0)?;
    ring.expect(
        Submission {
            length: 1,
            ..Submission::about(Opcode::Unmap, TOKEN, 0, MAPPED_AT)
        },
        status::OK,
    )?;
    let copy = Submission {
        second: shareable,
        argument: 8,
        length: 16,
        ..Submission::about(Opcode::MemoryCopy, TOKEN, sealable, 0)
    };
    ring.expect(copy, status::OK)?;
    ring.expect(seal(shareable), status::DENIED)?;
    let sealed = ring.expect(seal(sealable), status::OK)?.value;
    if sealed == sealable {
        return Err(Failure::MemoryAnswer);
    }
    ring.expect(seal(sealed), status::DENIED)?;
    ring.expect(
        Submission {
            handle: sealed,
            ..copy
        },
        status::DENIED,
    )?;
    let executable = Rights::READ.union(Rights::EXECUTE);
    ring.expect(duplicate_as(sealed, executable), status::DENIED)?;
    ring.expect(duplicate_as(sealed, Rights::READ), status::OK)?;
    ring.expect(
        Submission::about(Opcode::Close, TOKEN, sealable, 0),
        status::BAD_HANDLE,
    )?;
    let mapped = ring.expect(create(0), status::OK)?.value;
    ring.expect(map(mapped, flags::MAP_WRITE), status::OK)?;
    ring.expect(seal(mapped), status::BUSY)?;
    ring.expect(map(sealed, flags::MAP_EXECUTE), status::DENIED)?;
    let unmap = Submission {
        length: 1,
        ..Submission::about(Opcode::Unmap, TOKEN, 0, MAPPED_AT)
    };
    ring.expect(unmap, status::OK)?;
    // Each fresh address needs its own tables, which only an unmap that returns them keeps bounded.
    for step in 1..=witness::FRESH_MAPS {
        let at = MAPPED_AT + step * FRESH_STRIDE;
        ring.expect(
            Submission {
                argument: at,
                ..map(mapped, 0)
            },
            status::OK,
        )?;
        ring.expect(
            Submission {
                argument: at,
                ..unmap
            },
            status::OK,
        )?;
    }
    ring.expect(seal(mapped), status::OK)?;
    Ok(())
}

fn check_overlap(data: &Data, offset: usize) -> Result<(), Failure> {
    for base in (0..1024).step_by(64) {
        let mut observed = [0; 64];
        data.read(offset + base, &mut observed);
        if observed
            .iter()
            .enumerate()
            .any(|(index, &byte)| byte != (base + index) as u8)
        {
            return Err(Failure::MemoryAnswer);
        }
    }
    Ok(())
}

const WRITE_AT: usize = 0;
const READ_AT: usize = 2400;
const READ_ROOM: u32 = 64;
const MOVED: Rights = Rights::TRANSFER.union(Rights::READ);

// Writes that each move a handle fill the inbox; the refused one keeps its handle, and the reads
// return every committed message once, in order, each with the handle it moved.
fn channels(entry: &Entry) -> Result<(), Failure> {
    let mut ring = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::DataTaken)?;
    if entry.operand() == READER {
        return read_across(&mut ring, &mut data, entry.bootstrap_handle());
    }
    conserve(&mut ring, &mut data)?;
    write_across(&mut ring, &mut data, entry.bootstrap_handle())
}

fn conserve(ring: &mut Session, data: &mut Data) -> Result<(), Failure> {
    let created = ring.expect(
        Submission::simple(Opcode::ChannelCreate, TOKEN, 0),
        status::OK,
    )?;
    let (writer, reader) = (created.value, created.extra);
    let mut written = 0;
    let refused = loop {
        let moved = ring.expect(create(0), status::OK)?.value;
        compose(data, written, moved);
        let completion = ring.submit(channel(Opcode::ChannelWrite, writer, WRITE_AT))?;
        match completion.status {
            status::OK => written += 1,
            status::FULL => break moved,
            _ => return Err(Failure::ChannelAnswer),
        }
    };
    if written != 16 {
        return Err(Failure::WrittenTooFew);
    }
    ask_room(data);
    for sequence in 0..written {
        let completion = ring.expect(channel(Opcode::ChannelRead, reader, READ_AT), status::OK)?;
        if completion.value != 8 || completion.extra != 1 || payload(data) != sequence {
            return Err(Failure::MessageOutOfOrder);
        }
        let (handle, rights) = received(data);
        if rights != MOVED.bits() {
            return Err(Failure::MovedHandleLost);
        }
        ring.expect(close(handle), status::OK)?;
    }
    // An empty inbox arms the read; the next write readies it and the ring wait serves it.
    ring.publish(channel(Opcode::ChannelRead, reader, READ_AT));
    if witness_rt::call(Call::RingEnter, 0) != 0 {
        return Err(Failure::ReadNotReady);
    }
    compose(data, written, refused);
    let committed = ring.submit(channel(Opcode::ChannelWrite, writer, WRITE_AT))?;
    if committed.status != status::OK {
        return Err(Failure::RefusedHandleLost);
    }
    if witness_rt::call(Call::RingWait, ring.head.into()) != 1 {
        return Err(Failure::ReadNotReady);
    }
    let late = ring.collect()?;
    if late.status != status::OK || payload(data) != written {
        return Err(Failure::MessageOutOfOrder);
    }
    ring.expect(close(received(data).0), status::OK)?;
    ring.expect(close(writer), status::OK)?;
    ring.expect(
        channel(Opcode::ChannelRead, reader, READ_AT),
        status::PEER_CLOSED,
    )?;
    Ok(())
}

// The payload written into an endpoint before it moves, read back from its copy in the reader.
const QUEUED: u64 = 0x5EED_0FC0_FFEE;

// The reader tells the writer's world it was refused, so the kernel can let its world pay.
const UNPAID: u64 = 0xDEAD_BEEF;

// Moves a live endpoint, an endpoint to wait on and one the self-test kills in transit.
fn write_across(ring: &mut Session, data: &mut Data, birth: u64) -> Result<(), Failure> {
    let (sender, moved) = pair(ring)?;
    note(data, QUEUED);
    ring.expect(channel(Opcode::ChannelWrite, sender, WRITE_AT), status::OK)?;
    let (held, watched) = pair(ring)?;
    let (_, doomed) = pair(ring)?;
    for (sequence, handle) in [moved, watched, doomed].into_iter().enumerate() {
        compose(data, sequence as u64, handle);
        ring.expect(channel(Opcode::ChannelWrite, birth, WRITE_AT), status::OK)?;
    }
    // Nothing writes to `held`, so this read sleeps until the world is killed.
    awaited(ring, channel(Opcode::ChannelRead, held, READ_AT))?;
    Err(Failure::NotKilled)
}

fn read_across(ring: &mut Session, data: &mut Data, birth: u64) -> Result<(), Failure> {
    ask_room(data);
    if awaited(ring, channel(Opcode::ChannelRead, birth, READ_AT))?.status != status::NO_MEMORY {
        return Err(Failure::PaidUnasked);
    }
    ask_nothing(data);
    let kept = ring.submit(channel(Opcode::ChannelRead, birth, READ_AT))?;
    if kept.status != status::TOO_SMALL || kept.value != 8 || kept.extra != 1 {
        return Err(Failure::UnpaidLost);
    }
    note(data, UNPAID);
    ring.expect(channel(Opcode::ChannelWrite, birth, WRITE_AT), status::OK)?;
    ask_room(data);
    let moved = loop {
        let completion = ring.submit(channel(Opcode::ChannelRead, birth, READ_AT))?;
        match completion.status {
            status::NO_MEMORY => {}
            status::OK if payload(data) == 0 => break received(data),
            _ => return Err(Failure::MessageOutOfOrder),
        }
    };
    if moved.1 != MOVED.bits() {
        return Err(Failure::MovedHandleLost);
    }
    let copied = ring.expect(channel(Opcode::ChannelRead, moved.0, READ_AT), status::OK)?;
    if copied.extra != 0 || payload(data) != QUEUED {
        return Err(Failure::CopyLost);
    }
    let watched = next_moved(ring, data, birth, 1)?;
    if awaited(ring, channel(Opcode::ChannelRead, watched, READ_AT))?.status != status::PEER_CLOSED
    {
        return Err(Failure::ChannelAnswer);
    }
    let doomed = next_moved(ring, data, birth, 2)?;
    ring.expect(
        channel(Opcode::ChannelWrite, doomed, WRITE_AT),
        status::DEAD,
    )
    .map_err(|_| Failure::DeadAnswer)?;
    for handle in [doomed, watched, moved.0] {
        ring.expect(close(handle), status::OK)?;
    }
    if awaited(ring, channel(Opcode::ChannelRead, birth, READ_AT))?.status != status::PEER_CLOSED {
        return Err(Failure::ChannelAnswer);
    }
    Ok(())
}

// The server holds this call's reply right when it tells the client so.
const HELD: u64 = 0x0CA1_1ED0;

const THIRD: u32 = 3;

const FOURTH: u32 = 4;

// A server and a client in sibling worlds, born connected: an endpoint's handle cannot be
// duplicated, a call nobody receives times out, a call echoes, a right answers once, a dropped right
// abandons, and the server's death settles one received and one queued call.
fn calls(entry: &Entry) -> Result<(), Failure> {
    let mut ring = Session::open(entry)?;
    let mut data = Data::take(entry).ok_or(Failure::DataTaken)?;
    if entry.operand() == SERVER {
        return serve(&mut ring, &mut data, entry.bootstrap_handle());
    }
    call_across(&mut ring, &mut data, entry.bootstrap_handle())
}

fn serve(ring: &mut Session, data: &mut Data, birth: u64) -> Result<(), Failure> {
    ask_room(data);
    let first = awaited(ring, channel(Opcode::ChannelRead, birth, READ_AT))?;
    if first.status != status::OK || first.extra != 1 {
        return Err(Failure::ChannelAnswer);
    }
    let right = reply_right(data);
    let word = payload(data);
    compose(data, word, received(data).0);
    ring.expect(channel(Opcode::Reply, right, WRITE_AT), status::OK)?;
    note(data, word);
    ring.expect(channel(Opcode::Reply, right, WRITE_AT), status::BAD_HANDLE)
        .map_err(|_| Failure::SpentReplyAccepted)?;
    let dropped = received_call(ring, data, birth)?;
    ring.expect(close(dropped), status::OK)?;
    received_call(ring, data, birth)?;
    note(data, HELD);
    ring.expect(channel(Opcode::ChannelWrite, birth, WRITE_AT), status::OK)?;
    // Nothing writes to `idle`, so this read sleeps until the world is killed.
    let (idle, _) = pair(ring)?;
    awaited(ring, channel(Opcode::ChannelRead, idle, READ_AT))?;
    Err(Failure::NotKilled)
}

fn call_across(ring: &mut Session, data: &mut Data, birth: u64) -> Result<(), Failure> {
    ring.expect(duplicate_as(birth, Rights::READ), status::DENIED)
        .map_err(|_| Failure::EndpointDuplicated)?;
    time_out(ring, data)?;
    let (kept, moved) = pair(ring)?;
    request(data, Some(moved));
    let echoed = awaited(ring, calling(birth))?;
    if echoed.status != status::OK
        || echoed.value != 8
        || echoed.extra != 1
        || payload(data) != ECHOED
    {
        return Err(Failure::EchoLost);
    }
    let (returned, rights) = received(data);
    if rights != MOVED.bits() {
        return Err(Failure::MovedHandleLost);
    }
    note(data, QUEUED);
    ring.expect(channel(Opcode::ChannelWrite, kept, WRITE_AT), status::OK)?;
    ask_room(data);
    ring.expect(channel(Opcode::ChannelRead, returned, READ_AT), status::OK)?;
    if payload(data) != QUEUED {
        return Err(Failure::CopyLost);
    }
    request(data, None);
    let dropped = awaited(ring, calling(birth))?;
    if dropped.status != status::ABANDONED {
        return Err(Failure::NotAbandoned);
    }
    for token in [THIRD, FOURTH] {
        ring.publish(Submission {
            token,
            ..calling(birth)
        });
    }
    if witness_rt::call(Call::RingEnter, 0) != 0 {
        return Err(Failure::ChannelAnswer);
    }
    for _ in [THIRD, FOURTH] {
        let ended = loop {
            if let Ok(completion) = ring.collect() {
                break completion;
            }
            witness_rt::call(Call::RingWait, ring.head.into());
        };
        match (ended.token, ended.status) {
            (THIRD, status::ABANDONED) | (FOURTH, status::PEER_CLOSED) => {}
            (THIRD, _) => return Err(Failure::NotAbandoned),
            _ => return Err(Failure::QueuedCallNotClosed),
        }
    }
    ask_room(data);
    ring.expect(channel(Opcode::ChannelRead, birth, READ_AT), status::OK)?;
    if payload(data) != HELD {
        return Err(Failure::MessageOutOfOrder);
    }
    if awaited(ring, channel(Opcode::ChannelRead, birth, READ_AT))?.status != status::PEER_CLOSED {
        return Err(Failure::ChannelAnswer);
    }
    Ok(())
}

// The endpoint and buffer 0 of the echo server's synchronous thread, set before it starts.
static SYNC_ENDPOINT: AtomicU64 = AtomicU64::new(0);
static SYNC_DATA: AtomicU64 = AtomicU64::new(0);

// Below the kernel's placements: the server's buffer 1, then its second thread's stack page.
const SHARED_AT: u64 = MAPPED_AT;
const STACK_AT: u64 = MAPPED_AT + (1 << 20);
const STACK_TOP: u64 = STACK_AT + 4096;

const RING_BUFFER: u32 = 1;

const OFFERED: u64 = 0x0FFE_4ED0;

// The client's lent page, mapped at the same address in each world, and the word it holds.
const LENT_AT: u64 = MAPPED_AT + (2 << 20);
const LENT_WORD: u64 = 0x1E47_0B1E;

// What the client lends: the server may map it, never write it or pass it on writable.
const LENT: Rights = Rights::TRANSFER.union(Rights::READ).union(Rights::MAP);

// Endpoint rights, so the client can call through the endpoint it is given.
const ENDPOINT: Rights = Rights::TRANSFER.union(Rights::READ).union(Rights::WRITE);

// An echo server in one world and its client in another, born connected: the server's first
// thread answers on the ring from buffer 1, a thread it starts answers through `ReplyReceive`, and
// the client sees both echo its bytes and moved handle, and a dropped right abandon its call. The
// client then lends the server a page, which the client world's death takes back.
fn call_echo(entry: &Entry) -> Result<(), Failure> {
    let mut ring = Session::open(entry)?;
    if entry.operand() == SERVER {
        return echo_server(&mut ring, entry);
    }
    echo_client(&mut ring, entry)
}

fn echo_server(ring: &mut Session, entry: &Entry) -> Result<(), Failure> {
    let birth = entry.bootstrap_handle();
    let shared = ring.expect(create(flags::SHAREABLE), status::OK)?.value;
    ring.expect(map_at(shared, SHARED_AT), status::OK)?;
    ring.expect(
        Submission::about(
            Opcode::BufferRegister,
            TOKEN,
            shared,
            u64::from(RING_BUFFER),
        ),
        status::OK,
    )?;
    let mut data = Data::mapped(SHARED_AT);
    let stack = ring.expect(create(0), status::OK)?.value;
    ring.expect(map_at(stack, STACK_AT), status::OK)?;
    let nested_stack = ring.expect(create(0), status::OK)?.value;
    ring.expect(map_at(nested_stack, STACK_TOP), status::OK)?;
    let (nested_send, nested_receive) = pair(ring)?;
    nested_ipc::setup(nested_send, nested_receive, entry.buffer());
    ring.expect(
        Submission {
            offset: STACK_TOP + 4096,
            second: nested_ipc::THREAD,
            ..Submission::about(Opcode::ThreadCreate, TOKEN, 0, thread_entry())
        },
        status::OK,
    )?;
    SYNC_ENDPOINT.store(birth, Ordering::Release);
    SYNC_DATA.store(entry.buffer(), Ordering::Release);
    let start = Submission {
        offset: STACK_TOP,
        ..Submission::about(Opcode::ThreadCreate, TOKEN, 0, thread_entry())
    };
    ring.expect(start, status::OK)
        .map_err(|_| Failure::ThreadRefused)?;
    let (served, offered) = pair(ring)?;
    offer(&mut data, offered);
    ring.expect(on_ring(Opcode::ChannelWrite, birth, WRITE_AT), status::OK)?;
    ask_room(&mut data);
    let first = awaited(ring, on_ring(Opcode::ChannelRead, served, READ_AT))?;
    if first.status != status::OK || first.extra != 1 {
        return Err(Failure::ChannelAnswer);
    }
    let right = reply_right(&data);
    ring.expect(on_ring(Opcode::Reply, right, READ_AT), status::OK)?;
    ring.expect(on_ring(Opcode::Reply, right, READ_AT), status::BAD_HANDLE)
        .map_err(|_| Failure::SpentReplyAccepted)?;
    ask_room(&mut data);
    let second = awaited(ring, on_ring(Opcode::ChannelRead, served, READ_AT))?;
    let dropped = reply_right(&data);
    if second.status != status::OK || dropped == 0 {
        return Err(Failure::ChannelAnswer);
    }
    ring.expect(close(dropped), status::OK)?;
    map_lent(ring, &mut data, served)
}

// The lent page maps here read-only and shows the client's word. The client world's death takes
// the mapping away before its endpoint closes, so the range is no longer mapped.
fn map_lent(ring: &mut Session, data: &mut Data, served: u64) -> Result<(), Failure> {
    ask_room(data);
    let lent = awaited(ring, on_ring(Opcode::ChannelRead, served, READ_AT))?;
    let (object, rights) = received(data);
    if lent.status != status::OK || lent.extra != 1 || rights != LENT.bits() {
        return Err(Failure::ChannelAnswer);
    }
    let read_only = Submission {
        flags: 0,
        ..map_at(object, LENT_AT)
    };
    ring.expect(read_only, status::OK)?;
    let mut word = [0u8; 8];
    Data::mapped(LENT_AT).read(0, &mut word);
    if u64::from_le_bytes(word) != LENT_WORD {
        return Err(Failure::LentLost);
    }
    ask_room(data);
    if awaited(ring, on_ring(Opcode::ChannelRead, served, READ_AT))?.status != status::PEER_CLOSED {
        return Err(Failure::ChannelAnswer);
    }
    let unmap = Submission {
        length: 1,
        ..Submission::about(Opcode::Unmap, TOKEN, 0, LENT_AT)
    };
    ring.expect(unmap, status::NOT_FOUND)
        .map_err(|_| Failure::NotRevoked)?;
    Ok(())
}

// The second thread: each call it receives is answered with its own descriptor, which echoes its
// bytes and moves its handle back. A wrong answer ends the whole process, so the client sees it.
fn serve_synchronously(argument: u64) -> u64 {
    if let Some(worker) = checkpoint::worker(argument) {
        return worker;
    }
    let nic =
        witness::e1000e::WORKER..witness::e1000e::WORKER + witness::e1000e::GENERATIONS as u64;
    if nic.contains(&argument) {
        return e1000e::thread((argument - nic.start) as usize);
    }
    let nvme = witness::nvme::WORKER..witness::nvme::WORKER + witness::nvme::LANES as u64;
    if nvme.contains(&argument) {
        return nvme_driver::thread((argument - nvme.start) as usize);
    }
    let network =
        witness::network::WORKER..witness::network::WORKER + witness::network::LANES as u64;
    if network.contains(&argument) {
        return network::thread((argument - network.start) as usize);
    }
    if argument == nested_ipc::THREAD {
        return nested_ipc::thread();
    }
    if argument != 0 {
        return block_driver::bench::thread(argument);
    }
    let endpoint = SYNC_ENDPOINT.load(Ordering::Acquire);
    let mut data = Data::mapped(SYNC_DATA.load(Ordering::Acquire));
    ask_room(&mut data);
    let at = READ_AT as u64;
    let mut answer = witness_rt::call_with(Call::Receive, [endpoint, 0, at, u64::MAX, 0]);
    loop {
        // The client's world died.
        if answer == u64::from(status::PEER_CLOSED) {
            return 0;
        }
        if answer != u64::from(status::OK) {
            witness_rt::exit(Failure::ChannelAnswer as u64);
        }
        let nested = nested_ipc::call(&mut data);
        if nested != 0 {
            witness_rt::exit(nested);
        }
        let right = reply_right(&data);
        answer = witness_rt::call_with(Call::ReplyReceive, [right, endpoint, 0, at, u64::MAX]);
    }
}

fn echo_client(ring: &mut Session, entry: &Entry) -> Result<(), Failure> {
    let birth = entry.bootstrap_handle();
    let mut data = Data::take(entry).ok_or(Failure::DataTaken)?;
    ask_room(&mut data);
    let offer = awaited(ring, channel(Opcode::ChannelRead, birth, READ_AT))?;
    let (served, rights) = received(&data);
    if offer.status != status::OK || payload(&data) != OFFERED || rights != ENDPOINT.bits() {
        return Err(Failure::ChannelAnswer);
    }
    let at = READ_AT as u64;
    echoed(ring, &mut data, Failure::SyncEchoLost, |_| {
        witness_rt::call_with(Call::Call, [birth, 0, at, u64::MAX, 0]) as u32
    })?;
    echoed(ring, &mut data, Failure::EchoLost, |ring| {
        awaited(ring, calling(served)).map_or(status::NO_ROOM, |answer| answer.status)
    })?;
    request(&mut data, None);
    if awaited(ring, calling(served))?.status != status::ABANDONED {
        return Err(Failure::NotAbandoned);
    }
    lend(ring, &mut data, served)
}

// A word in a shareable object with one mapper slot, and a handle to it that may only map it read,
// moved to the server; the client then waits to be killed.
fn lend(ring: &mut Session, data: &mut Data, served: u64) -> Result<(), Failure> {
    let lendable = Submission {
        second: 1,
        ..create(flags::SHAREABLE)
    };
    let lent = ring.expect(lendable, status::OK)?.value;
    ring.expect(map_at(lent, LENT_AT), status::OK)?;
    Data::mapped(LENT_AT).write(0, &LENT_WORD.to_le_bytes());
    let copy = ring.expect(duplicate_as(lent, LENT), status::OK)?.value;
    compose(data, LENT_WORD, copy);
    data.write(
        WRITE_AT + message::ENTRIES_AT + 8,
        &LENT.bits().to_le_bytes(),
    );
    ring.expect(channel(Opcode::ChannelWrite, served, WRITE_AT), status::OK)?;
    // Nothing writes to `idle`, so this read sleeps until the world is killed.
    let (idle, _) = pair(ring)?;
    awaited(ring, channel(Opcode::ChannelRead, idle, READ_AT))?;
    Err(Failure::NotKilled)
}

// One call through `through` echoes its bytes and returns the handle it moved, which still names
// the channel the client kept the other end of.
fn echoed(
    ring: &mut Session,
    data: &mut Data,
    lost: Failure,
    through: impl FnOnce(&mut Session) -> u32,
) -> Result<(), Failure> {
    let (kept, moved) = pair(ring)?;
    request(data, Some(moved));
    if through(ring) != status::OK || payload(data) != ECHOED {
        return Err(lost);
    }
    let (returned, rights) = received(data);
    if rights != MOVED.bits() {
        return Err(Failure::MovedHandleLost);
    }
    note(data, QUEUED);
    ring.expect(channel(Opcode::ChannelWrite, kept, WRITE_AT), status::OK)?;
    ask_room(data);
    ring.expect(channel(Opcode::ChannelRead, returned, READ_AT), status::OK)?;
    if payload(data) != QUEUED {
        return Err(Failure::CopyLost);
    }
    for handle in [kept, returned] {
        ring.expect(close(handle), status::OK)?;
    }
    Ok(())
}

// The message that hands the client the ring path's endpoint.
fn offer(data: &mut Data, endpoint: u64) {
    note(data, OFFERED);
    let mut header = [0u8; 4];
    header.copy_from_slice(&1u32.to_le_bytes());
    data.write(WRITE_AT + message::HANDLES, &header);
    let mut entry = [0u8; message::ENTRY_BYTES];
    entry[..8].copy_from_slice(&endpoint.to_le_bytes());
    entry[8..12].copy_from_slice(&ENDPOINT.bits().to_le_bytes());
    data.write(WRITE_AT + message::ENTRIES_AT, &entry);
}

const fn on_ring(opcode: Opcode, handle: u64, at: usize) -> Submission {
    Submission {
        buffer: RING_BUFFER,
        ..channel(opcode, handle, at)
    }
}

const fn map_at(object: u64, address: u64) -> Submission {
    Submission {
        second: object,
        length: 1,
        flags: flags::MAP_WRITE,
        ..Submission::about(Opcode::Map, TOKEN, 0, address)
    }
}

// A call into an inbox nobody reads ends at its deadline; a timer tells the world's time.
fn time_out(ring: &mut Session, data: &mut Data) -> Result<(), Failure> {
    let (unread, unserved) = pair(ring)?;
    let now = awaited(ring, Submission::simple(Opcode::Timer, TOKEN, TIMER_NS))?;
    if now.status != status::OK {
        return Err(Failure::Refused);
    }
    request(data, None);
    let deadline = now.value.saturating_add(TIMER_NS);
    let ended = awaited(
        ring,
        Submission {
            argument: deadline,
            ..calling(unserved)
        },
    )?;
    if ended.status != status::TIMED_OUT {
        return Err(Failure::NotTimedOut);
    }
    for handle in [unserved, unread] {
        ring.expect(close(handle), status::OK)?;
    }
    Ok(())
}

// The call's message and the room for its reply, which lands in the same place.
fn request(data: &mut Data, moved: Option<u64>) {
    let mut header = [0u8; message::ENTRIES_AT];
    header[message::VERSION_AT..][..4].copy_from_slice(&message::VERSION.to_le_bytes());
    header[message::BYTES..][..4].copy_from_slice(&8u32.to_le_bytes());
    header[message::HANDLES..][..4].copy_from_slice(&u32::from(moved.is_some()).to_le_bytes());
    header[message::BYTE_CAPACITY..][..4].copy_from_slice(&READ_ROOM.to_le_bytes());
    header[message::HANDLE_CAPACITY..][..4].copy_from_slice(&1u32.to_le_bytes());
    data.write(READ_AT, &header);
    if let Some(moved) = moved {
        let mut entry = [0u8; message::ENTRY_BYTES];
        entry[..8].copy_from_slice(&moved.to_le_bytes());
        entry[8..12].copy_from_slice(&MOVED.bits().to_le_bytes());
        data.write(READ_AT + message::ENTRIES_AT, &entry);
    }
    data.write(READ_AT + message::BYTES_AT, &ECHOED.to_le_bytes());
}

// The reply right of the next call, read when it arrives.
fn received_call(ring: &mut Session, data: &Data, birth: u64) -> Result<u64, Failure> {
    let read = awaited(ring, channel(Opcode::ChannelRead, birth, READ_AT))?;
    let right = reply_right(data);
    if read.status != status::OK || right == 0 {
        return Err(Failure::ChannelAnswer);
    }
    Ok(right)
}

const fn calling(endpoint: u64) -> Submission {
    Submission {
        at: READ_AT as u64,
        ..Submission::about(Opcode::ChannelCall, TOKEN, endpoint, u64::MAX)
    }
}

fn reply_right(data: &Data) -> u64 {
    let mut right = [0u8; 8];
    data.read(READ_AT + message::REPLY, &mut right);
    u64::from_le_bytes(right)
}

fn next_moved(ring: &mut Session, data: &Data, birth: u64, sequence: u64) -> Result<u64, Failure> {
    ring.expect(channel(Opcode::ChannelRead, birth, READ_AT), status::OK)?;
    let (handle, rights) = received(data);
    if payload(data) != sequence || rights != MOVED.bits() {
        return Err(Failure::MessageOutOfOrder);
    }
    Ok(handle)
}

fn pair(ring: &mut Session) -> Result<(u64, u64), Failure> {
    let created = ring.expect(
        Submission::simple(Opcode::ChannelCreate, TOKEN, 0),
        status::OK,
    )?;
    Ok((created.value, created.extra))
}

// Served at once, or armed and served by the next ring wait.
fn awaited(ring: &mut Session, submission: Submission) -> Result<Completion, Failure> {
    ring.publish(submission);
    if witness_rt::call(Call::RingEnter, 0) == 0
        && witness_rt::call(Call::RingWait, ring.head.into()) != 1
    {
        return Err(Failure::ReadNotReady);
    }
    ring.collect()
}

fn note(data: &mut Data, word: u64) {
    let mut header = [0u8; message::ENTRIES_AT];
    header[message::VERSION_AT..][..4].copy_from_slice(&message::VERSION.to_le_bytes());
    header[message::BYTES..][..4].copy_from_slice(&8u32.to_le_bytes());
    data.write(WRITE_AT, &header);
    data.write(WRITE_AT + message::BYTES_AT, &word.to_le_bytes());
}

fn ask_nothing(data: &mut Data) {
    let mut header = [0u8; message::ENTRIES_AT];
    header[message::VERSION_AT..][..4].copy_from_slice(&message::VERSION.to_le_bytes());
    data.write(READ_AT, &header);
}

fn compose(data: &mut Data, sequence: u64, moved: u64) {
    let mut header = [0u8; message::ENTRIES_AT];
    header[message::VERSION_AT..][..4].copy_from_slice(&message::VERSION.to_le_bytes());
    header[message::BYTES..][..4].copy_from_slice(&8u32.to_le_bytes());
    header[message::HANDLES..][..4].copy_from_slice(&1u32.to_le_bytes());
    data.write(WRITE_AT, &header);
    let mut entry = [0u8; message::ENTRY_BYTES];
    entry[..8].copy_from_slice(&moved.to_le_bytes());
    entry[8..12].copy_from_slice(&MOVED.bits().to_le_bytes());
    data.write(WRITE_AT + message::ENTRIES_AT, &entry);
    data.write(WRITE_AT + message::BYTES_AT, &sequence.to_le_bytes());
}

fn ask_room(data: &mut Data) {
    let mut header = [0u8; message::ENTRIES_AT];
    header[message::VERSION_AT..][..4].copy_from_slice(&message::VERSION.to_le_bytes());
    header[message::BYTE_CAPACITY..][..4].copy_from_slice(&READ_ROOM.to_le_bytes());
    header[message::HANDLE_CAPACITY..][..4].copy_from_slice(&limits::MESSAGE_HANDLES.to_le_bytes());
    data.write(READ_AT, &header);
}

fn payload(data: &Data) -> u64 {
    let mut bytes = [0u8; 8];
    data.read(READ_AT + message::BYTES_AT, &mut bytes);
    u64::from_le_bytes(bytes)
}

fn received(data: &Data) -> (u64, u32) {
    let mut entry = [0u8; message::ENTRY_BYTES];
    data.read(READ_AT + message::ENTRIES_AT, &mut entry);
    let mut handle = [0u8; 8];
    handle.copy_from_slice(&entry[..8]);
    let rights = u32::from_le_bytes([entry[8], entry[9], entry[10], entry[11]]);
    (u64::from_le_bytes(handle), rights)
}

const fn channel(opcode: Opcode, endpoint: u64, at: usize) -> Submission {
    Submission {
        at: at as u64,
        ..Submission::about(opcode, TOKEN, endpoint, 0)
    }
}

const fn close(handle: u64) -> Submission {
    Submission::about(Opcode::Close, TOKEN, handle, 0)
}

// Below the kernel's placements and far above the image.
const MAPPED_AT: u64 = limits::PLACEMENT_START / 4;

// Odd in table spans and below the placements, so the pairs cross directory boundaries too.
const FRESH_STRIDE: u64 = 23 * (2 << 20);
const _: () = assert!(
    MAPPED_AT + (witness::FRESH_MAPS + 1) * FRESH_STRIDE <= limits::PLACEMENT_START,
    "the fresh maps stay below the kernel's placements"
);

const fn map(object: u64, flags: u64) -> Submission {
    Submission {
        second: object,
        length: 1,
        flags,
        ..Submission::about(Opcode::Map, TOKEN, 0, MAPPED_AT)
    }
}

const fn create(flags: u64) -> Submission {
    Submission {
        flags,
        ..Submission::simple(Opcode::MemoryCreate, TOKEN, 1)
    }
}

const fn seal(handle: u64) -> Submission {
    Submission {
        flags: flags::SEAL_READ,
        ..Submission::about(Opcode::MemorySeal, TOKEN, handle, 0)
    }
}

fn duplicate_as(handle: u64, rights: Rights) -> Submission {
    Submission::about(Opcode::Duplicate, TOKEN, handle, u64::from(rights.bits()))
}

// One submission at a time, each answered before the next is published.
struct Session {
    ring: Ring,
    next: u32,
    head: u32,
}

impl Session {
    fn open(entry: &Entry) -> Result<Self, Failure> {
        Ok(Self {
            ring: open_ring(entry)?,
            next: 0,
            head: 0,
        })
    }

    fn expect(&mut self, submission: Submission, wanted: u32) -> Result<Completion, Failure> {
        let completion = self.submit(submission)?;
        if completion.status != wanted {
            return Err(Failure::MemoryAnswer);
        }
        Ok(completion)
    }

    fn submit(&mut self, submission: Submission) -> Result<Completion, Failure> {
        self.publish(submission);
        if witness_rt::call(Call::RingEnter, 0) != 1 {
            return Err(Failure::NotServed);
        }
        self.collect()
    }

    fn publish(&mut self, submission: Submission) {
        self.ring.submit(self.next, submission);
        self.next = self.next.wrapping_add(1);
        self.ring.publish_submission_tail(self.next);
    }

    fn collect(&mut self) -> Result<Completion, Failure> {
        if self.ring.completion_tail() == self.head {
            return Err(Failure::NoCompletion);
        }
        let completion = self.ring.completion(self.head);
        self.head = self.head.wrapping_add(1);
        self.ring.release_completion_head(self.head);
        Ok(completion)
    }
}

fn open_ring(entry: &Entry) -> Result<Ring, Failure> {
    let ring = Ring::take(entry).ok_or(Failure::RingTaken)?;
    if ring.version() != native_abi::ring::VERSION {
        return Err(Failure::RingVersion);
    }
    Ok(ring)
}

fn completed(ring: &mut Ring) -> Result<Completion, Failure> {
    if ring.completion_tail() != 1 {
        return Err(Failure::NoCompletion);
    }
    let completion = ring.completion(0);
    ring.release_completion_head(1);
    if completion.status != status::OK {
        return Err(Failure::Refused);
    }
    Ok(completion)
}

fn exchange(entry: &Entry, submission: Submission) -> Result<Completion, Failure> {
    let mut ring = open_ring(entry)?;
    ring.submit(0, submission);
    ring.publish_submission_tail(1);
    if witness_rt::call(Call::RingEnter, 0) != 1 {
        return Err(Failure::NotServed);
    }
    completed(&mut ring)
}
