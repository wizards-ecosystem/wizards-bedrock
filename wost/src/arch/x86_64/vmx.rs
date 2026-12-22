use core::cell::Cell;
use core::fmt;
use core::marker::PhantomData;

use guest_cpu::control::{self, Cr0Write};
use guest_cpu::event::{self, DebugRegisters, PortAccess};
use guest_cpu::injection::{self, Injection};
use guest_cpu::nested::{self, PAGE_BYTES};
use guest_cpu::{cpuid, msr};
use native_abi::guest::{Event, Exit, MAX_RAM, Resume, Width};

use super::paging::AdmittedDeviceRange;
use super::{cpu, interrupt, percpu, xstate};
use crate::mm::counted::Counted;
use crate::mm::direct_pointer;
use crate::mm::nested::{Change, Fault, FrozenSpace, NestedSpace};
use crate::mm::pool::{self, ArenaFrame, ArenaId, ColourMask, Earmark, FrameKind};
use crate::sync::ThreadContext;

mod field;
mod host;
mod instruction;

use host::{Capabilities, HostState, Root};
use instruction::Registers;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    Unsupported(&'static str),
    NoMemory,
    OutsideRam,
    // A device writes the guest's memory behind the processor's back.
    HasDevice,
}

impl fmt::Display for Refusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(what) => write!(formatter, "this processor has no {what}"),
            Self::NoMemory => formatter.write_str("the arena has no frame for the guest"),
            Self::OutsideRam => formatter.write_str("the address is outside guest RAM"),
            Self::HasDevice => formatter.write_str("the guest owns a device"),
        }
    }
}

impl core::error::Error for Refusal {}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RunRefusal {
    NotStarted,
    // It answers a read no one waits for, or brings an interrupt the guest cannot take yet.
    BadResume,
    Stopped,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Start {
    pub rip: u64,
    pub rsi: u64,
    pub cr3: u64,
    pub gdt_base: u64,
}

// What the guest's time stamp counter reads.
#[derive(Clone, Copy)]
pub enum Counter<'source> {
    // The processor's counter plus this, modulo 2^64.
    Offset(u64),
    Served(&'source dyn Fn() -> u64),
}

#[derive(Clone, Copy, Debug)]
pub struct Clock<'source> {
    pub hz: u64,
    pub counter: Counter<'source>,
    // A reading of this processor's own counter; `u64::MAX` is none.
    pub deadline: u64,
}

impl fmt::Debug for Counter<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Offset(offset) => formatter.debug_tuple("Offset").field(offset).finish(),
            Self::Served(_) => formatter.write_str("Served"),
        }
    }
}

impl From<Fault> for Refusal {
    fn from(fault: Fault) -> Self {
        match fault {
            Fault::OutsideRam => Self::OutsideRam,
            Fault::NoMemory => Self::NoMemory,
        }
    }
}

pub fn supported() -> Result<(), Refusal> {
    Capabilities::read().map(|_| ())
}

const HOST_EXTENDED: usize = 0;
const GUEST_EXTENDED: usize = xstate::CEILING;
const GUEST_LIST: usize = 2 * xstate::CEILING;
const HOST_LIST: usize = GUEST_LIST + 128;
const GUEST_FIELDS: usize = GUEST_LIST + 256;
const LIST_ENTRY: usize = 16;

const _: () = assert!(
    GUEST_FIELDS + field::GUEST.len() * 8 <= PAGE_BYTES as usize
        && (msr::LISTED.len() + 1) * LIST_ENTRY <= HOST_LIST - GUEST_LIST,
    "a guest's processor state fits one frame"
);

// The frame the processor saves and loads around a guest: both extended states, the registers it
// swaps by list, and the control structure's guest fields while no structure holds them.
#[derive(Debug)]
struct StateFrame(ArenaFrame);

impl StateFrame {
    fn new(mut frame: ArenaFrame) -> Self {
        for (at, index) in msr::LISTED
            .into_iter()
            .chain([msr::KERNEL_GS_BASE])
            .enumerate()
        {
            set(&mut frame, GUEST_LIST + at * LIST_ENTRY, u64::from(index));
        }
        // Ring 3 never sets either register, so the host's values are zero.
        for (at, index) in [msr::KERNEL_GS_BASE, msr::LISTED[4]]
            .into_iter()
            .enumerate()
        {
            set(&mut frame, HOST_LIST + at * LIST_ENTRY, u64::from(index));
        }
        let state = Self(frame);
        // SAFETY: this owned frame holds an exclusive image of `CEILING` bytes at this offset.
        unsafe { xstate::write_initial(state.pointer(GUEST_EXTENDED)) };
        state
    }

    fn copy_of(&self, mut frame: ArenaFrame) -> Self {
        assert!(
            frame.copy_words_from(&self.0, 0..PAGE_BYTES as usize),
            "a processor state copy left its frame"
        );
        Self(frame)
    }

    fn address(&self, at: usize) -> u64 {
        self.0.address().get() + at as u64
    }

    fn pointer(&self, at: usize) -> *mut u8 {
        direct_pointer(self.0.address(), PAGE_BYTES)
            .unwrap_or_else(|| panic!("a guest lost its state frame"))
            .wrapping_add(at)
    }

    fn field(&self, index: usize) -> u64 {
        let mut word = [0; 8];
        assert!(
            self.0.read_at(GUEST_FIELDS + index * 8, &mut word),
            "a guest field lies outside its frame"
        );
        u64::from_le_bytes(word)
    }

    fn set_field(&mut self, index: usize, value: u64) {
        set(&mut self.0, GUEST_FIELDS + index * 8, value);
    }

    fn set_listed(&mut self, slot: usize, value: u64) {
        set(&mut self.0, GUEST_LIST + slot * LIST_ENTRY + 8, value);
    }

    fn listed(&self, slot: usize) -> u64 {
        let mut word = [0; 8];
        assert!(
            self.0
                .read_at(GUEST_LIST + slot * LIST_ENTRY + 8, &mut word),
            "a listed register lies outside its frame"
        );
        u64::from_le_bytes(word)
    }

    fn load_guest(&mut self) {
        // SAFETY: this frame's first image is exclusive, aligned and sized by the policy.
        unsafe { xstate::save(self.pointer(HOST_EXTENDED)) };
        // SAFETY: `new` or an earlier `load_host` wrote the second image, aligned and disjoint.
        unsafe { xstate::restore(self.pointer(GUEST_EXTENDED)) };
    }

    fn load_host(&mut self) {
        // SAFETY: as in `load_guest`; the guest cannot change which components are enabled.
        unsafe { xstate::save(self.pointer(GUEST_EXTENDED)) };
        // SAFETY: `load_guest` saved this image earlier in the same interval.
        unsafe { xstate::restore(self.pointer(HOST_EXTENDED)) };
    }
}

fn set(frame: &mut ArenaFrame, at: usize, value: u64) {
    assert!(
        frame.write_at(at, &value.to_le_bytes()),
        "a state word lies outside its frame"
    );
}

// What the engine keeps of a guest's processor outside its control structure.
#[derive(Clone, Copy, Debug)]
struct Processor {
    registers: Registers,
    debug: DebugRegisters,
    attributes: u64,
    task_priority: u64,
    started: bool,
    halted: bool,
    // The port read the guest waits on.
    reading: Option<(u16, Width)>,
    injection: Option<Injection>,
    // An interrupt accepted for the guest and not yet delivered.
    pending: Option<u8>,
    interruptible: bool,
}

impl Processor {
    const EMPTY: Self = Self {
        registers: Registers::EMPTY,
        debug: DebugRegisters::START,
        attributes: msr::START_PAGE_ATTRIBUTES,
        task_priority: 0,
        started: false,
        halted: false,
        reading: None,
        injection: None,
        pending: None,
        interruptible: false,
    };

    fn accept(&mut self, resume: Resume) -> Result<(), RunRefusal> {
        if !self.started {
            return Err(RunRefusal::NotStarted);
        }
        if resume.interrupt.is_some() && !self.interruptible
            || resume.read.is_some() && self.reading.is_none()
        {
            return Err(RunRefusal::BadResume);
        }
        if let Some(value) = resume.read
            && let Some((_, width)) = self.reading.take()
        {
            let answered = &mut self.registers.general[0];
            *answered = event::merge_port_value(*answered, width, value);
        }
        if resume.interrupt.is_some() {
            self.pending = resume.interrupt;
            self.interruptible = false;
        }
        Ok(())
    }
}

// Control fields that follow what each run asks for, written only when they change.
#[derive(Clone, Copy, Default, Debug)]
struct Written {
    primary: Option<u64>,
    offset: Option<u64>,
    timer: Option<u64>,
}

fn write_changed(root: &mut Root, known: &mut Option<u64>, at: u64, value: u64) {
    if *known != Some(value) {
        // SAFETY: the callers pass the entry controls, the counter offset and the timer, none of
        // which widens what the guest reaches.
        unsafe { root.current.write(at, value) };
        *known = Some(value);
    }
}

// Guest RAM and one virtual processor. A processor holds the guest only inside one interval of
// `run` with interrupts off, so between intervals it may move to another.
pub struct Guest {
    memory: NestedSpace,
    region: ArenaFrame,
    structure: ArenaFrame,
    bitmap: ArenaFrame,
    state: StateFrame,
    processor: Processor,
    capabilities: Capabilities,
    host: HostState,
    written: Written,
    // Whether the control structure, not the state frame, holds the guest's fields.
    programmed: bool,
    // The processor whose cached nested translations are current.
    cached: Option<usize>,
    one_thread_at_a_time: PhantomData<Cell<()>>,
}

impl fmt::Debug for Guest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Guest")
            .field("memory", &self.memory)
            .field("processor", &self.processor)
            .finish_non_exhaustive()
    }
}

enum Step {
    Again,
    // The host has an interrupt to take first.
    Interrupted,
    Report(Event),
}

impl Guest {
    pub const FRAMES: u32 = 5;

    pub fn new(earmark: &mut Earmark, bytes: u64) -> Result<Self, Refusal> {
        if bytes == 0 || bytes > MAX_RAM || !bytes.is_multiple_of(PAGE_BYTES) {
            return Err(Refusal::OutsideRam);
        }
        let capabilities = Capabilities::read()?;
        let memory = NestedSpace::new(take(earmark, FrameKind::Table)?, bytes);
        let state = StateFrame::new(take(earmark, FrameKind::ArenaData)?);
        Self::assemble(earmark, capabilities, memory, state, Processor::EMPTY)
    }

    // Needs `image.frames_for(colours)` frames, and shares the image's own only within `colours`.
    pub fn restore(
        earmark: &mut Earmark,
        image: &GuestImage,
        colours: ColourMask,
    ) -> Result<Self, Refusal> {
        let capabilities = Capabilities::read()?;
        let root = take(earmark, FrameKind::Table)?;
        let memory = if image.0.memory.is_within(colours) {
            NestedSpace::over(root, &image.0.memory)
        } else {
            NestedSpace::copy_of(root, &image.0.memory, earmark)
        };
        let state = image.0.state.copy_of(take(earmark, FrameKind::ArenaData)?);
        Self::assemble(earmark, capabilities, memory, state, image.0.processor)
    }

    fn assemble(
        earmark: &mut Earmark,
        capabilities: Capabilities,
        memory: NestedSpace,
        state: StateFrame,
        mut processor: Processor,
    ) -> Result<Self, Refusal> {
        let mut region = take(earmark, FrameKind::ArenaData)?;
        let mut structure = take(earmark, FrameKind::ArenaData)?;
        let mut bitmap = take(earmark, FrameKind::ArenaData)?;
        for frame in [&mut region, &mut structure] {
            set(frame, 0, u64::from(capabilities.revision));
        }
        for word in 0..PAGE_BYTES as usize / 8 {
            set(&mut bitmap, word * 8, msr::bitmap_word(word));
        }
        processor.registers.host_stack = 0;
        Ok(Self {
            memory,
            region,
            structure,
            bitmap,
            state,
            processor,
            capabilities,
            host: HostState::UNKNOWN,
            written: Written::default(),
            programmed: false,
            cached: None,
            one_thread_at_a_time: PhantomData,
        })
    }

    pub fn bytes(&self) -> u64 {
        self.memory.bytes()
    }

    #[must_use = "a guest starts once"]
    pub fn start(&mut self, start: Start) -> bool {
        if self.processor.started {
            return false;
        }
        for (index, at) in field::GUEST.into_iter().enumerate() {
            self.state.set_field(index, field::at_start(at, start));
        }
        self.processor.registers.general[6] = start.rsi;
        self.processor.started = true;
        true
    }

    pub const fn is_started(&self) -> bool {
        self.processor.started
    }

    pub fn read(&self, at: u64, into: &mut [u8]) -> Result<(), Refusal> {
        Ok(self.memory.read(at, into)?)
    }

    pub fn write(
        &mut self,
        context: &mut ThreadContext,
        at: u64,
        from: &[u8],
    ) -> Result<(), Refusal> {
        // A refused write may still have replaced a page with its copy.
        self.cached = None;
        self.memory.write(context, at, from)?;
        Ok(())
    }

    // Gives the guest every page from `from` on for `bytes`, so none is made while it runs.
    pub fn populate(
        &mut self,
        context: &mut ThreadContext,
        from: u64,
        bytes: u64,
    ) -> Result<(), Refusal> {
        self.cached = None;
        for at in (from..from.saturating_add(bytes)).step_by(PAGE_BYTES as usize) {
            self.memory.own(context, at)?;
        }
        Ok(())
    }

    // Shows the guest the pages of `range` that `shown` admits by their offset, from `at`.
    pub fn map_device(
        &mut self,
        context: &mut ThreadContext,
        at: u64,
        range: &AdmittedDeviceRange,
        shown: impl Fn(u64) -> bool,
    ) -> Result<(), Refusal> {
        self.cached = None;
        Ok(self.memory.map_device(context, at, range, shown)?)
    }

    pub fn unmap_devices(&mut self, from: u64, bytes: u64) {
        self.cached = None;
        self.memory.unmap_devices(from, bytes);
    }

    pub const fn has_device(&self) -> bool {
        self.memory.is_lent()
    }

    pub(crate) const fn memory_mut(&mut self) -> &mut NestedSpace {
        &mut self.memory
    }

    // `proceed` runs with interrupts enabled after each host interrupt; `false` ends the run.
    // `signalled` runs with interrupts off before each entry, so an interrupt after it ends the
    // stay; `true` reports a message of the guest's device.
    pub fn run(
        &mut self,
        context: &mut ThreadContext,
        resume: Resume,
        clock: Clock<'_>,
        proceed: &mut dyn FnMut() -> bool,
        signalled: &dyn Fn() -> bool,
    ) -> Result<Exit, RunRefusal> {
        self.processor.accept(resume)?;
        if let Some((port, width)) = self.processor.reading {
            return Ok(self.exit(Event::PortRead { port, width }));
        }
        loop {
            let exclusion = interrupt::disable();
            assert!(
                exclusion.were_enabled(),
                "a guest runs only where the host takes interrupts"
            );
            let event = if signalled() {
                Some(Event::DeviceMessage)
            } else {
                self.interval(context, &clock, resume.wants_window)
            };
            exclusion.restore();
            match event {
                Some(event) => return Ok(self.exit(event)),
                None if proceed() => {}
                None => return Err(RunRefusal::Stopped),
            }
        }
    }

    const fn exit(&self, event: Event) -> Exit {
        Exit {
            event,
            interruptible: self.processor.interruptible,
        }
    }

    // One stay of the guest on this processor; `None` leaves for an interrupt of the host.
    fn interval(
        &mut self,
        context: &mut ThreadContext,
        clock: &Clock<'_>,
        wants_window: bool,
    ) -> Option<Event> {
        // SAFETY: both frames hold the revision, are this guest's, and `&mut self` with interrupts
        // off keeps them on this processor until the interval's drop.
        let mut root = unsafe { Root::enter(&self.region, &self.structure, !self.programmed) };
        if !self.programmed {
            self.program(&mut root);
        }
        self.host.load(&mut root);
        let here = percpu::processor();
        if self.cached != Some(here) {
            root.current.invalidate(nested::pointer(self.memory.root()));
            self.cached = Some(here);
        }
        self.state.load_guest();
        let mut launched = false;
        let event = loop {
            if let Some(event) = self.prepare(&mut root, clock, wants_window) {
                break Some(event);
            }
            // SAFETY: `program`, `HostState::load` and `prepare` wrote every field, and
            // `load_guest` installed the guest's extended state.
            let entered = unsafe { root.current.enter(&mut self.processor.registers, launched) };
            if let Err(error) = entered {
                panic!("the processor refused a guest entry with error {error}");
            }
            launched = true;
            match self.serve(context, &mut root, clock) {
                Step::Again => {}
                Step::Interrupted => break None,
                Step::Report(event) => break Some(event),
            }
        };
        self.state.load_host();
        self.processor.interruptible = event.is_some()
            && self.processor.pending.is_none()
            && self.processor.injection.is_none()
            && takes_interrupts(&root);
        event
    }

    fn program(&mut self, root: &mut Root) {
        let capabilities = &self.capabilities;
        let exceptions =
            1 << injection::DEBUG | 1 << injection::ALIGNMENT | 1u64 << injection::MACHINE_CHECK;
        let gs_slot = msr::LISTED.len();
        let fixed = [
            (field::PIN_CONTROLS, u64::from(capabilities.pin)),
            (field::SECONDARY_CONTROLS, u64::from(capabilities.secondary)),
            (field::EXIT_CONTROLS, u64::from(capabilities.exit)),
            (field::ENTRY_CONTROLS, u64::from(capabilities.entry)),
            (field::EXCEPTION_BITMAP, exceptions),
            (field::PAGE_FAULT_MASK, 0),
            (field::PAGE_FAULT_MATCH, 0),
            (field::CR3_TARGETS, 0),
            (field::MSR_BITMAP, self.bitmap.address().get()),
            (field::NESTED_POINTER, nested::pointer(self.memory.root())),
            // The exit stores into the entry the next one loads.
            (
                field::EXIT_STORE_LIST,
                self.state.address(GUEST_LIST + gs_slot * LIST_ENTRY),
            ),
            (field::EXIT_STORE_COUNT, 1),
            (field::EXIT_LOAD_LIST, self.state.address(HOST_LIST)),
            (field::EXIT_LOAD_COUNT, 2),
            (field::ENTRY_LOAD_LIST, self.state.address(GUEST_LIST)),
            (field::ENTRY_LOAD_COUNT, gs_slot as u64 + 1),
            (field::ENTRY_EVENT, 0),
            (field::CR0_MASK, !control::CR0_GUEST),
            (field::CR4_MASK, !control::CR4_GUEST),
        ];
        let saved = field::GUEST
            .into_iter()
            .enumerate()
            .map(|(index, at)| (at, self.state.field(index)));
        for (at, value) in fixed.into_iter().chain(saved) {
            // SAFETY: the lists, bitmap and nested root are this guest's own frames, the controls
            // exit on all the guest must not reach, and the rest is guest state.
            unsafe { root.current.write(at, value) };
        }
        self.written = Written::default();
        self.programmed = true;
    }

    // Queues what the next entry delivers, or reports an event that needs no entry.
    fn prepare(&mut self, root: &mut Root, clock: &Clock<'_>, wants_window: bool) -> Option<Event> {
        let processor = &mut self.processor;
        let mut watch = processor.pending.is_some() || wants_window;
        if let Some(injection) = processor.injection.take() {
            inject(root, injection);
        } else if processor.pending.is_some() || processor.halted || wants_window {
            let open = takes_interrupts(root);
            if let Some(vector) = processor.pending.filter(|_| open) {
                processor.pending = None;
                processor.halted = false;
                inject(root, Injection::interrupt(vector));
                watch = wants_window;
            } else if processor.halted {
                return Some(Event::Halted);
            } else if open {
                return Some(Event::Interruptible);
            }
        }
        let left = if clock.deadline == u64::MAX {
            u64::MAX
        } else {
            clock.deadline.saturating_sub(cpu::timestamp())
        };
        let ticks = (left >> self.capabilities.timer_shift).min(u64::from(u32::MAX));
        let mut primary = self.capabilities.primary;
        if watch {
            primary |= host::INTERRUPT_WINDOW;
        }
        match clock.counter {
            Counter::Offset(offset) => {
                primary |= host::OFFSET_COUNTER;
                write_changed(
                    root,
                    &mut self.written.offset,
                    field::COUNTER_OFFSET,
                    offset,
                );
            }
            Counter::Served(_) => primary |= host::COUNTER_READS,
        }
        write_changed(root, &mut self.written.timer, field::TIMER, ticks);
        write_changed(
            root,
            &mut self.written.primary,
            field::PRIMARY_CONTROLS,
            u64::from(primary),
        );
        None
    }

    fn serve(&mut self, context: &mut ThreadContext, root: &mut Root, clock: &Clock<'_>) -> Step {
        const ENTRY_FAILED: u32 = 1 << 31;
        const MACHINE_CHECK: u32 = 41;
        const EVENT_VALID: u32 = 1 << 31;
        let reason = root.current.read(field::EXIT_REASON) as u32;
        assert!(
            reason & !ENTRY_FAILED != MACHINE_CHECK,
            "a machine check arrived while a guest was entered"
        );
        if reason & ENTRY_FAILED != 0 {
            return unsupported(reason);
        }
        let interrupted = root.current.read(field::INTERRUPTED_EVENT) as u32;
        if interrupted & EVENT_VALID != 0
            && let Some(again) = Injection::again(
                interrupted,
                root.current.read(field::INTERRUPTED_EVENT_CODE) as u32,
                root.current.read(field::INSTRUCTION_LENGTH) as u32,
            )
        {
            match again.external() {
                Some(vector) => self.processor.pending = Some(vector),
                None => self.processor.injection = Some(again),
            }
        }
        match reason {
            0 => self.exception(root),
            1 => return Step::Interrupted,
            2 => return Step::Report(Event::Shutdown),
            52 if clock.deadline <= cpu::timestamp() => return Step::Report(Event::Deadline),
            // An interrupt window opened, or the timer ran out before its deadline.
            7 | 52 => {}
            10 => self.identify(root, clock.hz),
            12 => {
                advance(root);
                if root.current.read(field::RFLAGS) & RFLAGS_IF == 0 {
                    return Step::Report(Event::Shutdown);
                }
                self.processor.halted = true;
            }
            // INVD and WBINVD: guest memory stays coherent without either.
            13 | 54 => advance(root),
            15 => self.fault(Injection::protection()),
            16 | 51 => {
                let value = guest_counter(clock);
                self.answer(value);
                if reason == 51 {
                    self.processor.registers.general[1] = self.state.listed(4);
                }
                advance(root);
            }
            // GETSEC, the VMX instructions, MONITOR, MWAIT, XSETBV and the random sources.
            11 | 18..=27 | 36 | 39 | 50 | 53 | 55 | 57 | 59 | 61 => {
                self.fault(Injection::invalid_opcode());
            }
            28 => return self.control_register(root),
            29 => self.debug_register(root),
            30 => return self.port(root),
            31 => self.read_msr(root, clock),
            32 => self.write_msr(root),
            48 => {
                let at = root.current.read(field::FAULTING_PAGE);
                return match self.memory.own(context, at) {
                    Ok(Change::Filled) => Step::Again,
                    Ok(Change::Replaced) => {
                        root.current.invalidate(nested::pointer(self.memory.root()));
                        Step::Again
                    }
                    Err(Fault::NoMemory) => Step::Report(Event::NoMemory),
                    Err(Fault::OutsideRam) => Step::Report(Event::OutsideRam {
                        page: at / PAGE_BYTES,
                    }),
                };
            }
            _ => return unsupported(reason),
        }
        Step::Again
    }

    fn fault(&mut self, exception: Injection) {
        self.processor.injection = Some(exception);
    }

    fn exception(&mut self, root: &mut Root) {
        let information = root.current.read(field::EXIT_EVENT) as u32;
        let Some(found) = Injection::again(
            information,
            root.current.read(field::EXIT_EVENT_CODE) as u32,
            root.current.read(field::INSTRUCTION_LENGTH) as u32,
        ) else {
            panic!("a guest exception exit names no exception");
        };
        if found.vector() == injection::NON_MASKABLE && crate::panic::is_panicking() {
            percpu::acknowledge_stop();
        }
        assert!(
            !matches!(
                found.vector(),
                injection::NON_MASKABLE | injection::MACHINE_CHECK
            ),
            "vector {} arrived while a guest ran",
            found.vector()
        );
        if found.vector() == injection::DEBUG {
            self.processor
                .debug
                .report(root.current.read(field::QUALIFICATION));
            // The next entry checks that a step under a one-instruction block is recorded.
            if root.current.read(field::RFLAGS) & RFLAGS_TF != 0
                && root.current.read(field::BLOCKING) & BLOCKED != 0
            {
                let pending = root.current.read(field::PENDING_DEBUG);
                write_guest(root, field::PENDING_DEBUG, pending | SINGLE_STEP);
            }
        }
        self.processor.injection = Some(found);
    }

    fn answer(&mut self, value: u64) {
        self.processor.registers.general[0] = value & 0xffff_ffff;
        self.processor.registers.general[2] = value >> 32;
    }

    fn identify(&mut self, root: &mut Root, hz: u64) {
        let general = &mut self.processor.registers.general;
        let found = cpuid::answer(general[0] as u32, general[1] as u32, hz, |leaf, subleaf| {
            let host = core::arch::x86_64::__cpuid_count(leaf, subleaf);
            cpuid::Leaf {
                eax: host.eax,
                ebx: host.ebx,
                ecx: host.ecx,
                edx: host.edx,
            }
        });
        general[0] = u64::from(found.eax);
        general[1] = u64::from(found.ecx);
        general[2] = u64::from(found.edx);
        general[3] = u64::from(found.ebx);
        advance(root);
    }

    fn general(&self, root: &Root, register: u8) -> u64 {
        if register == STACK_POINTER {
            root.current.read(field::RSP)
        } else {
            self.processor.registers.general[usize::from(register)]
        }
    }

    fn set_general(&mut self, root: &mut Root, register: u8, value: u64) {
        if register == STACK_POINTER {
            write_guest(root, field::RSP, value);
        } else {
            self.processor.registers.general[usize::from(register)] = value;
        }
    }

    fn control_register(&mut self, root: &mut Root) -> Step {
        let qualification = root.current.read(field::QUALIFICATION);
        let register = (qualification >> 8 & 0xf) as u8;
        match (qualification & 0xf, qualification >> 4 & 3) {
            (0, 0) => match control::write_cr0(self.general(root, register)) {
                Cr0Write::Accept { real, shadow } => {
                    write_guest(root, field::CR0, real);
                    write_guest(root, field::CR0_SHADOW, shadow);
                }
                Cr0Write::Fault => {
                    self.fault(Injection::protection());
                    return Step::Again;
                }
                Cr0Write::LeavesLongMode => return Step::Report(Event::Shutdown),
            },
            (8, 0) => {
                let value = self.general(root, register);
                if value > 0xf {
                    self.fault(Injection::protection());
                    return Step::Again;
                }
                self.processor.task_priority = value;
            }
            (8, 1) => {
                let value = self.processor.task_priority;
                self.set_general(root, register, value);
            }
            // Only a change to a bit the guest may not have exits here.
            (4, 0) => {
                self.fault(Injection::protection());
                return Step::Again;
            }
            _ => return unsupported(28),
        }
        advance(root);
        Step::Again
    }

    fn debug_register(&mut self, root: &mut Root) {
        const READS: u64 = 1 << 4;
        let qualification = root.current.read(field::QUALIFICATION);
        let debug = (qualification & 7) as u8;
        let register = (qualification >> 8 & 0xf) as u8;
        if qualification & READS != 0 {
            let value = self.processor.debug.read(debug);
            self.set_general(root, register, value);
        } else {
            let value = self.general(root, register);
            if !self.processor.debug.write(debug, value) {
                self.fault(Injection::protection());
                return;
            }
        }
        advance(root);
    }

    fn port(&mut self, root: &mut Root) -> Step {
        let qualification = root.current.read(field::QUALIFICATION);
        let Some(access) = PortAccess::from_qualification(qualification) else {
            return unsupported(30);
        };
        let PortAccess { port, width, reads } = access;
        advance(root);
        Step::Report(if reads {
            self.processor.reading = Some((port, width));
            Event::PortRead { port, width }
        } else {
            Event::PortWrite {
                port,
                width,
                value: event::port_value(self.processor.registers.general[0], width),
            }
        })
    }

    fn read_msr(&mut self, root: &mut Root, clock: &Clock<'_>) {
        let index = self.processor.registers.general[1] as u32;
        let value = match msr::read(index, self.capabilities.speculation) {
            msr::Read::Value(value) => value,
            msr::Read::Counter => guest_counter(clock),
            msr::Read::Efer => root.current.read(field::EFER),
            msr::Read::PageAttributes => self.processor.attributes,
            msr::Read::Fault => return self.fault(Injection::protection()),
        };
        self.answer(value);
        advance(root);
    }

    fn write_msr(&mut self, root: &mut Root) {
        let general = &self.processor.registers.general;
        let value = general[2] << 32 | general[0] & 0xffff_ffff;
        match msr::write(general[1] as u32, value) {
            msr::Write::Ignore => {}
            msr::Write::Efer(value) => write_guest(root, field::EFER, value),
            msr::Write::PageAttributes(value) => self.processor.attributes = value,
            msr::Write::Listed(slot, value) => self.state.set_listed(slot, value),
            msr::Write::Fault => return self.fault(Injection::protection()),
        }
        advance(root);
    }

    pub fn freeze(
        &self,
        context: &mut ThreadContext,
        arena: ArenaId,
    ) -> Result<GuestImage, Refusal> {
        if self.has_device() {
            return Err(Refusal::HasDevice);
        }
        let mut earmark = pool::earmark(context, arena, 2).map_err(|_| Refusal::NoMemory)?;
        let mut state = self
            .state
            .copy_of(take(&mut earmark, FrameKind::ArenaData)?);
        let home = take(&mut earmark, FrameKind::ArenaObject)?;
        let memory = self.memory.freeze(context, arena)?;
        if self.programmed {
            let exclusion = interrupt::disable();
            {
                // SAFETY: both frames hold the revision and are this guest's, which no other
                // thread reaches while this one borrows it, and interrupts are off.
                let root = unsafe { Root::enter(&self.region, &self.structure, false) };
                for (index, at) in field::GUEST.into_iter().enumerate() {
                    state.set_field(index, root.current.read(at));
                }
            }
            exclusion.restore();
        }
        Ok(GuestImage(Counted::new(
            Frozen {
                memory,
                state,
                processor: self.processor,
            },
            home,
        )))
    }
}

struct Frozen {
    memory: FrozenSpace,
    state: StateFrame,
    processor: Processor,
}

// A frozen guest: its touched pages and processor state, freed with the last clone of this value.
#[derive(Clone)]
pub struct GuestImage(Counted<Frozen>);

impl GuestImage {
    pub fn bytes(&self) -> u64 {
        self.0.memory.bytes()
    }

    pub fn frames_for(&self, colours: ColourMask) -> u32 {
        if self.0.memory.is_within(colours) {
            Guest::FRAMES
        } else {
            Guest::FRAMES + self.0.memory.frames()
        }
    }
}

impl fmt::Debug for GuestImage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("GuestImage")
            .field("bytes", &self.bytes())
            .finish_non_exhaustive()
    }
}

const STACK_POINTER: u8 = 4;
const RFLAGS_IF: u64 = 1 << 9;
const RFLAGS_TF: u64 = 1 << 8;
// Blocking by STI and by a stack segment load, each for one instruction.
const BLOCKED: u64 = 3;
const SINGLE_STEP: u64 = 1 << 14;

fn take(earmark: &mut Earmark, kind: FrameKind) -> Result<ArenaFrame, Refusal> {
    earmark.take(kind).ok_or(Refusal::NoMemory)
}

const fn unsupported(reason: u32) -> Step {
    Step::Report(Event::Unsupported {
        reason: reason as u16,
    })
}

fn guest_counter(clock: &Clock<'_>) -> u64 {
    match clock.counter {
        Counter::Offset(offset) => cpu::timestamp().wrapping_add(offset),
        Counter::Served(serve) => serve(),
    }
}

fn write_guest(root: &mut Root, at: u64, value: u64) {
    // SAFETY: the callers name guest state only, which the processor checks on entry.
    unsafe { root.current.write(at, value) };
}

fn inject(root: &mut Root, injection: Injection) {
    write_guest(root, field::ENTRY_EVENT_CODE, u64::from(injection.code()));
    write_guest(
        root,
        field::ENTRY_EVENT_LENGTH,
        u64::from(injection.length()),
    );
    write_guest(root, field::ENTRY_EVENT, u64::from(injection.information()));
}

fn takes_interrupts(root: &Root) -> bool {
    root.current.read(field::RFLAGS) & RFLAGS_IF != 0
        && root.current.read(field::BLOCKING) & BLOCKED == 0
}

// Steps the guest past the instruction that exited, as its completion would have.
fn advance(root: &mut Root) {
    const LONG_CODE: u64 = 1 << 13;
    let rip = root.current.read(field::RIP);
    let mut next = rip.wrapping_add(root.current.read(field::INSTRUCTION_LENGTH));
    if next >> 32 != rip >> 32 && root.current.read(field::CS_ACCESS) & LONG_CODE == 0 {
        next &= u64::from(u32::MAX);
    }
    write_guest(root, field::RIP, next);
    let blocking = root.current.read(field::BLOCKING);
    if blocking & BLOCKED != 0 {
        write_guest(root, field::BLOCKING, blocking & !BLOCKED);
    }
    if root.current.read(field::RFLAGS) & RFLAGS_TF != 0 {
        let pending = root.current.read(field::PENDING_DEBUG);
        write_guest(root, field::PENDING_DEBUG, pending | SINGLE_STEP);
    }
}
