use core::fmt;

use boot_record::{Record, Verdict};
use native_abi::guest::{Event, Exit, Resume, Width};
use wost::arch::current::vmx::{self, Clock, Counter, Guest, Refusal, RunRefusal, Start};
use wost::mm::pool;

use crate::arch::current::debug_exit;
use crate::thread::ThreadContext;
use crate::world::{self, registry};
use crate::{error, info, time};

const RAM: u64 = 8 << 20;
const COPIES: u32 = 4;
const TOUCHED_FRAMES: u32 = 64;
const PRESENT_WRITABLE: u64 = 3;
const LARGE_PAGE: u64 = 1 << 7;
const ROOT: u64 = 0x1000;
const GDT: u64 = 0x4000;
const IDT: u64 = 0x5000;
const IDT_POINTER: u64 = 0x9000;
const CODE: u64 = 0x1_0000;
const HANDLER: u64 = CODE + PROGRAM.len() as u64;
const VECTOR: u8 = 0x20;
const ANSWER: u32 = 0x5a5a_1234;
const ANSWERED: u64 = 0x30_0000;
const FEATURES: u64 = 0x30_0004;
const COUNTED: u64 = 0x30_0010;
const HIDDEN_FEATURES: u32 = 1 << 5 | 1 << 26 | 1 << 27;

// Writes 'A' to 0x3f8, stores what 0x80 answers at ANSWERED, CPUID.1:ECX at FEATURES and the time
// stamp counter after it, then halts with interrupts on and writes COUNTED to 0x500 per interrupt.
const PROGRAM: [u8; 82] = [
    0x48, 0xc7, 0xc4, 0x00, 0x00, 0x02, 0x00, 0x0f, 0x01, 0x1c, 0x25, 0x00, 0x90, 0x00, 0x00, 0x66,
    0xba, 0xf8, 0x03, 0xb0, 0x41, 0xee, 0x66, 0xba, 0x80, 0x00, 0xed, 0x89, 0x04, 0x25, 0x00, 0x00,
    0x30, 0x00, 0xb8, 0x01, 0x00, 0x00, 0x00, 0x0f, 0xa2, 0x89, 0x0c, 0x25, 0x04, 0x00, 0x30, 0x00,
    0x0f, 0x31, 0x48, 0xc1, 0xe2, 0x20, 0x48, 0x09, 0xd0, 0x48, 0x89, 0x04, 0x25, 0x08, 0x00, 0x30,
    0x00, 0xfb, 0xf4, 0x48, 0x8b, 0x04, 0x25, 0x10, 0x00, 0x30, 0x00, 0x66, 0xba, 0x00, 0x05, 0xef,
    0xeb, 0xf0,
];

// Increments COUNTED and returns.
const INTERRUPT: [u8; 10] = [0x48, 0xff, 0x04, 0x25, 0x10, 0x00, 0x30, 0x00, 0x48, 0xcf];

#[derive(Debug)]
enum Failure {
    Refused(Refusal),
    Run(RunRefusal),
    Arena(pool::Refused),
    Unexpected(&'static str, Exit),
    Wrong(&'static str, u64),
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(reason) => write!(formatter, "{reason}"),
            Self::Run(reason) => write!(formatter, "the guest could not run: {reason:?}"),
            Self::Arena(reason) => write!(formatter, "{reason}"),
            Self::Unexpected(what, exit) => write!(formatter, "{what} exited with {exit:?}"),
            Self::Wrong(what, found) => write!(formatter, "{what} is {found:#x}"),
        }
    }
}

impl From<Refusal> for Failure {
    fn from(reason: Refusal) -> Self {
        Self::Refused(reason)
    }
}

pub(crate) fn run(context: &mut ThreadContext) {
    info!("vmx-smoke: image marker v1");
    let result = exercise(context);
    match &result {
        Ok(()) => info!("vmx-smoke: guest exits, interrupts and clones verified"),
        Err(reason) => error!("vmx-smoke: {reason}"),
    }
    let passed = result.is_ok();
    info!(
        "{}",
        Record::Verdict(Verdict {
            passed: usize::from(passed),
            failed: usize::from(!passed),
            expected: 1,
        })
    );
    debug_exit::report(debug_exit::Verdict::from_passed(passed));
    assert!(passed, "VMX smoke failed");
}

fn exercise(context: &mut ThreadContext) -> Result<(), Failure> {
    vmx::supported()?;
    let arena = world::root()
        .and_then(registry::hold)
        .ok_or(Failure::Refused(Refusal::NoMemory))?
        .arena();
    let mut earmark = pool::earmark(context, arena, Guest::FRAMES).map_err(Failure::Arena)?;
    let mut guest = Guest::new(&mut earmark, RAM)?;
    load(context, &mut guest)?;
    if !guest.start(Start {
        rip: CODE,
        rsi: 0,
        cr3: ROOT,
        gdt_base: GDT,
    }) {
        return Err(Failure::Wrong("second start", 0));
    }
    let written = step(context, &mut guest, Resume::default())?;
    if written.event
        != (Event::PortWrite {
            port: 0x3f8,
            width: Width::Byte,
            value: u32::from(b'A'),
        })
    {
        return Err(Failure::Unexpected("console write", written));
    }
    let asked = step(context, &mut guest, Resume::default())?;
    if asked.event
        != (Event::PortRead {
            port: 0x80,
            width: Width::Long,
        })
    {
        return Err(Failure::Unexpected("port read", asked));
    }
    let halted = step(
        context,
        &mut guest,
        Resume {
            read: Some(ANSWER),
            ..Resume::default()
        },
    )?;
    if halted.event != Event::Halted || !halted.interruptible {
        return Err(Failure::Unexpected("halt", halted));
    }
    expect(&guest, "port answer", ANSWERED, u64::from(ANSWER), 4)?;
    let mut features = [0; 4];
    guest.read(FEATURES, &mut features)?;
    if u32::from_le_bytes(features) & HIDDEN_FEATURES != 0 {
        return Err(Failure::Wrong(
            "hidden features",
            u64::from(u32::from_le_bytes(features)),
        ));
    }
    interrupt(context, &mut guest, 1)?;

    let start = time::now_ns();
    let image = guest.freeze(context, arena)?;
    let frozen = time::now_ns();
    for copy in 0..COPIES {
        let begun = time::now_ns();
        let mut earmark = pool::earmark(context, arena, Guest::FRAMES + TOUCHED_FRAMES)
            .map_err(Failure::Arena)?;
        let mut clone = Guest::restore(&mut earmark, &image, pool::full_mask())?;
        drop(earmark);
        let restored = time::now_ns();
        for round in 0..=copy {
            interrupt(context, &mut clone, 2 + round)?;
        }
        info!(
            "vmx-smoke: clone {copy} restored in {} ns, ran in {} ns",
            restored - begun,
            time::now_ns() - restored
        );
    }
    info!("vmx-smoke: froze in {} ns", frozen - start);
    drop(image);
    interrupt(context, &mut guest, 2)
}

fn load(context: &mut ThreadContext, guest: &mut Guest) -> Result<(), Failure> {
    let mut store = |at: u64, word: u64| guest.write(context, at, &word.to_le_bytes());
    store(ROOT, (ROOT + 0x1000) | PRESENT_WRITABLE)?;
    store(ROOT + 0x1000, (ROOT + 0x2000) | PRESENT_WRITABLE)?;
    for page in 0..RAM >> 21 {
        store(
            ROOT + 0x2000 + page * 8,
            page << 21 | LARGE_PAGE | PRESENT_WRITABLE,
        )?;
    }
    store(GDT + 0x10, 0x00af_9b00_0000_ffff)?;
    store(GDT + 0x18, 0x00cf_9300_0000_ffff)?;
    let gate = IDT + u64::from(VECTOR) * 16;
    store(
        gate,
        (HANDLER & 0xffff) | 0x10 << 16 | 0x8e00 << 32 | (HANDLER >> 16 & 0xffff) << 48,
    )?;
    store(gate + 8, 0)?;
    guest.write(context, IDT_POINTER, &0x0fffu16.to_le_bytes())?;
    guest.write(context, IDT_POINTER + 2, &IDT.to_le_bytes())?;
    guest.write(context, CODE, &PROGRAM)?;
    guest.write(context, HANDLER, &INTERRUPT)?;
    Ok(())
}

// One interrupt wakes the guest, whose handler counts it and whose loop reports the count.
fn interrupt(context: &mut ThreadContext, guest: &mut Guest, expected: u32) -> Result<(), Failure> {
    let reported = step(
        context,
        guest,
        Resume {
            interrupt: Some(VECTOR),
            ..Resume::default()
        },
    )?;
    if reported.event
        != (Event::PortWrite {
            port: 0x500,
            width: Width::Long,
            value: expected,
        })
    {
        return Err(Failure::Unexpected("interrupt count", reported));
    }
    let halted = step(context, guest, Resume::default())?;
    if halted.event != Event::Halted {
        return Err(Failure::Unexpected("halt after an interrupt", halted));
    }
    expect(guest, "count", COUNTED, u64::from(expected), 8)
}

fn expect(
    guest: &Guest,
    what: &'static str,
    at: u64,
    expected: u64,
    bytes: usize,
) -> Result<(), Failure> {
    let mut found = [0; 8];
    guest.read(at, &mut found[..bytes])?;
    let found = u64::from_le_bytes(found);
    if found == expected {
        Ok(())
    } else {
        Err(Failure::Wrong(what, found))
    }
}

fn step(context: &mut ThreadContext, guest: &mut Guest, resume: Resume) -> Result<Exit, Failure> {
    let clock = Clock {
        hz: time::counter_hz(),
        counter: Counter::Offset(0),
        deadline: u64::MAX,
    };
    guest
        .run(context, resume, clock, &mut || true, &|| false)
        .map_err(Failure::Run)
}
