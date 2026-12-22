#![expect(
    unsafe_code,
    reason = "the ring 3 runtime: entry, call gate, ring access, probes and filter code"
)]
#![no_std]

mod ingress;

use core::arch::asm;
use core::cell::Cell;
use core::ops::Range;
use core::panic::PanicInfo;
use core::ptr;
use core::sync::atomic::{Ordering, compiler_fence};

use native_abi::guest::DeviceFacts;
use native_abi::ring::{
    COMPLETION_BYTES, COMPLETIONS, COMPLETIONS_AT, Completion, DATA_BYTES, ENTRIES_AT, Opcode,
    SUBMISSION_BYTES, SUBMISSIONS, Submission, flags, header, status,
};
use native_abi::{Call, GATE_VECTOR, PAGE_BYTES, entry, witness};

pub use ingress::{IngressFilter, Refused};

const ALIGNMENT_CHECK: u64 = 1 << 18;

const NESTED_TASK: u64 = 1 << 14;

const NONCANONICAL: u64 = 0x0000_8000_0000_0000;

const KERNEL_HALF: u64 = 0xffff_8000_0000_0000;

const PANICKED: u64 = u64::MAX;

const BACKDOOR_PORT: u16 = 0x5658;

const BACKDOOR_GET_TIME: u64 = 0x17;

const TIME_PAGE_BYTES: usize = 4096;

// Only `Entry::read` makes one, so the ring address in it is the kernel's.
#[derive(Debug)]
pub struct Entry {
    version: u64,
    argument: u64,
    bootstrap_handle: u64,
    operand: u64,
    ring: u64,
    buffer: u64,
    time: u64,
    ring_taken: Cell<bool>,
    data_taken: Cell<bool>,
}

impl Entry {
    pub const fn version(&self) -> u64 {
        self.version
    }

    pub const fn argument(&self) -> u64 {
        self.argument
    }

    pub const fn bootstrap_handle(&self) -> u64 {
        self.bootstrap_handle
    }

    pub const fn operand(&self) -> u64 {
        self.operand
    }

    pub const fn ring(&self) -> u64 {
        self.ring
    }

    pub const fn buffer(&self) -> u64 {
        self.buffer
    }

    pub const fn time(&self) -> u64 {
        self.time
    }

    /// # Safety
    ///
    /// `block` must be the stack pointer the kernel entered the program with, read before
    /// anything is pushed.
    pub unsafe fn read(block: *const u64) -> Self {
        let word = |offset: usize| {
            // SAFETY: the caller passes the entry stack pointer, under which the kernel wrote the
            // aligned, initialized entry block that `offset` indexes.
            unsafe { block.wrapping_byte_add(offset).read() }
        };
        Self {
            version: word(entry::offset::VERSION),
            argument: word(entry::offset::ARGUMENT),
            bootstrap_handle: word(entry::offset::BOOTSTRAP_HANDLE),
            operand: word(entry::offset::OPERAND),
            ring: word(entry::offset::RING),
            buffer: word(entry::offset::BUFFER),
            time: word(entry::offset::TIME),
            ring_taken: Cell::new(false),
            data_taken: Cell::new(false),
        }
    }
}

#[macro_export]
macro_rules! entry {
    ($main:path) => {
        const __WITNESS_MAIN: fn(&$crate::Entry) -> u64 = $main;

        // `allow`, since `expect` never fires in a macro; the caller must `deny`, not `forbid`.
        #[allow(unsafe_code, reason = "witness-rt code expanding under the caller's deny")]
        #[unsafe(naked)]
        #[unsafe(no_mangle)]
        unsafe extern "C" fn _start() -> ! {
            ::core::arch::naked_asm!(
                "mov rdi, rsp",
                "call {start}",
                "ud2",
                start = sym __witness_start,
            )
        }

        #[allow(unsafe_code, reason = "witness-rt code expanding under the caller's deny")]
        unsafe extern "C" fn __witness_start(block: *const u64) -> ! {
            // SAFETY: `_start` passes the stack pointer it was entered with and pushed nothing.
            let entry = unsafe { $crate::Entry::read(block) };
            $crate::exit(__WITNESS_MAIN(&entry))
        }
    };
}

// The start of a thread the program creates: the kernel enters it with its argument in `rdi` and
// `rsp` on a 16-byte aligned top, so the trampoline's `call` leaves the alignment Rust expects.
// `thread_entry()` names the trampoline for `ThreadCreate`.
#[macro_export]
macro_rules! thread_entry {
    ($main:path) => {
        const __WITNESS_THREAD: fn(u64) -> u64 = $main;

        #[allow(unsafe_code, reason = "witness-rt code expanding under the caller's deny")]
        #[unsafe(naked)]
        unsafe extern "C" fn __witness_thread() -> ! {
            ::core::arch::naked_asm!(
                "call {start}",
                "ud2",
                start = sym __witness_thread_start,
            )
        }

        extern "C" fn __witness_thread_start(argument: u64) -> ! {
            $crate::exit_thread(__WITNESS_THREAD(argument))
        }

        fn thread_entry() -> u64 {
            __witness_thread as usize as u64
        }
    };
}

// A user-half thread base is set only through `set_thread_base`, so `fs:0` never reads memory a
// live reference covers.
pub fn call(call: Call, argument: u64) -> u64 {
    call_with(call, [argument, 0, 0, 0, 0])
}

// The arguments in `rdi`, `rsi`, `rdx`, `r10` and `r8`, as the synchronous calls take them.
pub fn call_with(call: Call, arguments: [u64; 5]) -> u64 {
    if call.number() == Call::ThreadBase.number() && arguments[0] < NONCANONICAL {
        fault_with(arguments[0]);
    }
    if [Call::GuestRead, Call::GuestWrite].contains(&Call::decode(call.number())) {
        fault_with(call.number());
    }
    if call.number() == Call::Checkpoint.number() {
        return checkpoint();
    }
    gate(call, arguments)
}

#[unsafe(naked)]
pub extern "sysv64" fn checkpoint() -> u64 {
    ::core::arch::naked_asm!(
        "push rbp",
        "push rbx",
        "push r12",
        "push r13",
        "push r14",
        "push r15",
        "sub rsp, 8",
        "stmxcsr [rsp]",
        "fnstcw [rsp + 4]",
        "xor edi, edi",
        "mov rax, {checkpoint}",
        "pushfq",
        "or qword ptr [rsp], {set}",
        "popfq",
        "int {gate}",
        "pushfq",
        "and qword ptr [rsp], {clear}",
        "popfq",
        "test rdi, rdi",
        "cmovnz rax, rdi",
        "ldmxcsr [rsp]",
        "fldcw [rsp + 4]",
        "add rsp, 8",
        "pop r15",
        "pop r14",
        "pop r13",
        "pop r12",
        "pop rbx",
        "pop rbp",
        "ret",
        checkpoint = const Call::Checkpoint.number(),
        gate = const GATE_VECTOR,
        set = const ALIGNMENT_CHECK,
        clear = const !ALIGNMENT_CHECK.cast_signed(),
    )
}

pub fn guest_read(guest: u64, address: u64, into: &mut [u8]) -> u64 {
    let target = into.as_mut_ptr().expose_provenance() as u64;
    gate(
        Call::GuestRead,
        [guest, address, target, into.len() as u64, 0],
    )
}

pub fn guest_attach(guest: u64, generation: u64, facts: &mut [u8; DeviceFacts::BYTES]) -> u64 {
    let target = facts.as_mut_ptr().expose_provenance() as u64;
    gate(Call::GuestAttach, [guest, generation, target, 0, 0])
}

pub fn guest_write(guest: u64, address: u64, bytes: &[u8]) -> u64 {
    let source = bytes.as_ptr().expose_provenance() as u64;
    gate(
        Call::GuestWrite,
        [guest, address, source, bytes.len() as u64, 0],
    )
}

pub fn set_thread_base(word: &'static u64) -> u64 {
    gate(
        Call::ThreadBase,
        [ptr::from_ref(word).addr() as u64, 0, 0, 0, 0],
    )
}

// `AC` is set only across the gate, so trap entry must establish SMAP and no Rust access runs
// under alignment checking.
fn gate(call: Call, [rdi, rsi, rdx, r10, r8]: [u64; 5]) -> u64 {
    let answer;
    // SAFETY: the gate enters the kernel, which preserves every register but `rax` and writes
    // only memory it shares with the program; the flags are restored around it.
    unsafe {
        asm!(
            "pushfq",
            "or qword ptr [rsp], {set}",
            "popfq",
            "int {gate}",
            "pushfq",
            "and qword ptr [rsp], {clear}",
            "popfq",
            gate = const GATE_VECTOR,
            set = const ALIGNMENT_CHECK,
            clear = const !ALIGNMENT_CHECK.cast_signed(),
            inout("rax") call.number() => answer,
            in("rdi") rdi,
            in("rsi") rsi,
            in("rdx") rdx,
            in("r10") r10,
            in("r8") r8,
        );
    }
    answer
}

pub fn exit(status: u64) -> ! {
    gate(Call::Exit, [status, 0, 0, 0, 0]);
    fault_with(Call::Exit.number())
}

pub fn exit_thread(status: u64) -> ! {
    gate(Call::ThreadExit, [status, 0, 0, 0, 0]);
    fault_with(Call::ThreadExit.number())
}

pub fn fault_with(marker: u64) -> ! {
    // SAFETY: `ud2` raises `#UD`, which ends the program; nothing after it runs.
    unsafe { asm!("ud2", in("rax") marker, options(noreturn, nomem, nostack)) }
}

// Only a kernel-half target, whose fetch from ring 3 always faults, so no program code is reached.
pub fn jump_to_kernel(target: u64) -> ! {
    if target < KERNEL_HALF {
        fault_with(target);
    }
    // SAFETY: a ring 3 fetch from the kernel half faults and ends the program.
    unsafe { asm!("jmp rax", in("rax") target, options(noreturn, nomem, nostack)) }
}

// Only a kernel-half address, whose read from ring 3 always faults, so no program memory is read.
pub fn read_kernel(address: u64) -> ! {
    if address < KERNEL_HALF {
        fault_with(address);
    }
    // SAFETY: a ring 3 load from the kernel half faults and ends the program.
    unsafe {
        asm!(
            "mov rax, [rax]",
            "ud2",
            in("rax") address,
            options(noreturn, readonly, nostack),
        )
    }
}

// The kernel keeps `EFER.SCE` clear, so `syscall` raises `#UD` with the marker still in `rax`.
pub fn execute_syscall(marker: u64) -> ! {
    // SAFETY: `syscall` either raises `#UD` or enters the kernel, which ends the program; `ud2`
    // ends it if neither does.
    unsafe {
        asm!(
            "syscall",
            "ud2",
            in("rax") marker,
            options(noreturn, nomem, nostack),
        )
    }
}

// The word at the thread base; a base that names no readable page ends the program.
pub fn thread_word() -> u64 {
    let word;
    // SAFETY: the load reads through `FS` only, writes nothing and either returns a value or faults.
    unsafe {
        asm!(
            "mov {word}, qword ptr fs:[0]",
            word = out(reg) word,
            options(readonly, nostack, preserves_flags),
        );
    }
    word
}

// An aligned `u64` of the time page, which the kernel maps read-only for the program's life.
pub fn time_word(entry: &Entry, offset: usize) -> u64 {
    assert!(
        offset.is_multiple_of(8) && offset < TIME_PAGE_BYTES,
        "a time-page read left the page"
    );
    let word = ptr::with_exposed_provenance::<u64>(entry.time as usize + offset);
    // SAFETY: only `Entry::read` makes an entry, so `time` is the page the kernel mapped readable,
    // and the aligned word lies inside it.
    unsafe { word.read_volatile() }
}

// `rdtsc` with the marker in `rax`, so a trapped read leaves the marker for the fault record.
pub fn read_counter_with(marker: u64) -> ! {
    // SAFETY: `rdtsc` either traps, which ends the program, or returns into `ud2`, which does.
    unsafe {
        asm!(
            "rdtsc",
            "ud2",
            in("rax") marker,
            options(noreturn, nomem, nostack),
        )
    }
}

// A refused `in` faults with the magic still in `rax`; a served one overwrites it before `ud2`.
pub fn probe_backdoor() -> ! {
    // SAFETY: the `in` either faults, which ends the program, or writes only registers and returns
    // into `ud2`, which ends it.
    unsafe {
        asm!(
            "in eax, dx",
            "ud2",
            in("rax") witness::BACKDOOR_MAGIC,
            in("rcx") BACKDOOR_GET_TIME,
            in("dx") BACKDOOR_PORT,
            options(noreturn, nomem, nostack),
        )
    }
}

pub fn enter_with_noncanonical_stack(call: Call) -> ! {
    // SAFETY: the kernel refuses to return to a noncanonical stack and ends the program; were it to
    // return, `ud2` faults on that stack and ends it too.
    unsafe {
        asm!(
            "mov rsp, {stack}",
            "int {gate}",
            "ud2",
            gate = const GATE_VECTOR,
            stack = in(reg) NONCANONICAL,
            in("rax") call.number(),
            options(noreturn),
        )
    }
}

pub fn enter_with_nested_task(call: Call) -> ! {
    // SAFETY: the kernel refuses to return with `RFLAGS.NT` set and ends the program; were it to
    // return, `ud2` ends it.
    unsafe {
        asm!(
            "pushfq",
            "or qword ptr [rsp], {nested}",
            "popfq",
            "int {gate}",
            "ud2",
            gate = const GATE_VECTOR,
            nested = const NESTED_TASK,
            in("rax") call.number(),
            options(noreturn),
        )
    }
}

// The kernel maps the ring where the entry block says; `take` hands out one view.
#[derive(Debug)]
pub struct Ring {
    base: usize,
}

impl Ring {
    pub fn take(entry: &Entry) -> Option<Self> {
        (!entry.ring_taken.replace(true)).then_some(Self {
            base: entry.ring as usize,
        })
    }

    // The ring at `base`, handed to a thread by the one that took it.
    pub fn mapped(base: u64) -> Self {
        Self {
            base: base as usize,
        }
    }

    fn at<T>(&self, offset: usize) -> *mut T {
        ptr::with_exposed_provenance_mut(self.base + offset)
    }

    fn load(&self, offset: usize) -> u32 {
        // SAFETY: the ring is mapped for the program's life, and `offset` names an aligned header
        // word inside its first page.
        unsafe { self.at::<u32>(offset).read_volatile() }
    }

    fn store(&mut self, offset: usize, value: u32) {
        // SAFETY: as in `load`; the program owns this index word by the ring protocol.
        unsafe { self.at::<u32>(offset).write_volatile(value) }
    }

    pub fn version(&self) -> u32 {
        self.load(header::VERSION)
    }

    pub fn rekey_delta(&self) -> u64 {
        u64::from(self.load(header::REKEY)) | (u64::from(self.load(header::REKEY + 4)) << 32)
    }

    pub fn submit(&mut self, index: u32, submission: Submission) {
        assert!(
            !ingress::reaches_code(submission),
            "a submission names the addresses of a filter's code"
        );
        self.enqueue(index, submission);
    }

    fn enqueue(&self, index: u32, submission: Submission) {
        let slot = (index % SUBMISSIONS) as usize;
        let entry = self.at::<[u8; SUBMISSION_BYTES]>(ENTRIES_AT + slot * SUBMISSION_BYTES);
        // SAFETY: the slot lies inside the mapped entry page, aligned to its entry size.
        unsafe { entry.write_volatile(submission.encode()) }
    }

    // x86 keeps stores in order; the fence keeps the compiler from moving the entry after this.
    pub fn publish_submission_tail(&mut self, tail: u32) {
        compiler_fence(Ordering::Release);
        self.store(header::SUBMISSION_TAIL, tail);
    }

    pub fn submission_head(&self) -> u32 {
        let head = self.load(header::SUBMISSION_HEAD);
        compiler_fence(Ordering::Acquire);
        head
    }

    pub fn completion_tail(&self) -> u32 {
        let tail = self.load(header::COMPLETION_TAIL);
        compiler_fence(Ordering::Acquire);
        tail
    }

    pub fn completion(&self, index: u32) -> Completion {
        let slot = (index % COMPLETIONS) as usize;
        let entry = self.at::<[u8; COMPLETION_BYTES]>(COMPLETIONS_AT + slot * COMPLETION_BYTES);
        // SAFETY: the slot lies inside the mapped entry page, aligned to its entry size.
        Completion::decode(&unsafe { entry.read_volatile() })
    }

    pub fn release_completion_head(&mut self, head: u32) {
        compiler_fence(Ordering::Release);
        self.store(header::COMPLETION_HEAD, head);
    }

    // One operation from start to end, on a ring where nothing is pending or unread.
    fn complete(&mut self, submission: Submission) -> Option<u64> {
        let index = self.submission_head();
        if self.completion_tail() != index {
            return None;
        }
        let next = index.wrapping_add(1);
        self.enqueue(index, submission);
        self.publish_submission_tail(next);
        call(Call::RingEnter, 0);
        if self.completion_tail() == index {
            call(Call::RingWait, index.into());
        }
        if self.completion_tail() != next {
            return None;
        }
        let answer = self.completion(index);
        self.release_completion_head(next);
        (answer.status == status::OK).then_some(answer.value)
    }

    // New zeroed pages at `base`, below the window that peers share. The kernel refuses a range that
    // is taken, and the object's one handle ends here, so nothing else in the program names them.
    fn map_private(&mut self, base: u64, bytes: usize) -> Option<usize> {
        let pages = u32::try_from(bytes.div_ceil(PAGE_BYTES)).ok()?;
        let end = base.checked_add(u64::from(pages) * PAGE_BYTES as u64)?;
        if base == 0 || end > SharedMemory::WINDOW.start {
            return None;
        }
        let memory = self.complete(Submission::simple(Opcode::MemoryCreate, 0, pages.into()))?;
        let mapped = self.complete(Submission {
            second: memory,
            argument: base,
            length: pages,
            flags: flags::MAP_WRITE,
            ..Submission::simple(Opcode::Map, 0, 0)
        });
        self.complete(Submission::about(Opcode::Close, 0, memory, 0))?;
        mapped.map(|_| base as usize)
    }

    // Keeps `value` for the program's life in memory of its own. `None` when the kernel refuses it.
    pub fn place<T>(&mut self, base: u64, value: T) -> Option<&'static mut T> {
        const {
            assert!(
                align_of::<T>() <= PAGE_BYTES && size_of::<T>() != 0,
                "a placed value needs a page or less of alignment and some bytes"
            );
        }
        let place = ptr::with_exposed_provenance_mut::<T>(self.map_private(base, size_of::<T>())?);
        // SAFETY: the range is mapped writable for the whole value and starts on a page.
        unsafe { place.write(value) };
        // SAFETY: the value was just written, and nothing else names memory `map_private` answers.
        Some(unsafe { &mut *place })
    }

    // Zeroed bytes for the program's life, which never pass through a call stack.
    pub fn place_zeroed<const N: usize>(&mut self, base: u64) -> Option<&'static mut [u8; N]> {
        const { assert!(N != 0, "no bytes to place") };
        let place = ptr::with_exposed_provenance_mut::<[u8; N]>(self.map_private(base, N)?);
        // SAFETY: the pages are new, zeroed and mapped writable, and nothing else names them.
        Some(unsafe { &mut *place })
    }
}

// An array can lower to eight volatile byte loads. A buffer may start at any byte.
#[repr(C, packed)]
struct UnalignedWord(u64);

// Buffer 0, mapped where the entry block says; `take` hands out one view.
#[derive(Debug)]
pub struct Data {
    base: usize,
}

impl Data {
    pub fn take(entry: &Entry) -> Option<Self> {
        (!entry.data_taken.replace(true)).then_some(Self {
            base: entry.buffer as usize,
        })
    }

    // A page the program mapped writable at `base` for its life, such as a registered buffer, or
    // buffer 0 handed to a thread it created. All accesses are volatile.
    pub fn mapped(base: u64) -> Self {
        Self {
            base: base as usize,
        }
    }

    pub fn read_u16(&self, at: usize) -> u16 {
        let word = ptr::with_exposed_provenance::<u16>(self.word_address(at));
        // SAFETY: the aligned word lies within the mapped data page.
        u16::from_le(unsafe { word.read_volatile() })
    }

    pub fn write_u16(&mut self, at: usize, value: u16) {
        let word = ptr::with_exposed_provenance_mut::<u16>(self.word_address(at));
        // SAFETY: the aligned word lies within the writable data page.
        unsafe { word.write_volatile(value.to_le()) };
    }

    fn word_address(&self, at: usize) -> usize {
        let address = self.address(at, size_of::<u16>());
        assert!(
            address.is_multiple_of(align_of::<u16>()),
            "unaligned data word"
        );
        address
    }

    #[inline]
    fn address(&self, at: usize, len: usize) -> usize {
        assert!(
            self.base <= usize::MAX - DATA_BYTES && at <= DATA_BYTES && len <= DATA_BYTES - at,
            "access outside data page"
        );
        self.base + at
    }

    #[inline]
    pub fn write(&mut self, at: usize, bytes: &[u8]) {
        let mut target = ptr::with_exposed_provenance_mut::<u8>(self.address(at, bytes.len()));
        let (words, tail) = bytes.as_chunks::<8>();
        for word in words {
            let value = UnalignedWord(u64::from_ne_bytes(*word));
            // SAFETY: each byte-aligned word lies inside the checked writable page.
            unsafe { target.cast::<UnalignedWord>().write_volatile(value) };
            target = target.wrapping_add(8);
        }
        for &byte in tail {
            // SAFETY: the tail lies inside the same checked range.
            unsafe { target.write_volatile(byte) };
            target = target.wrapping_add(1);
        }
    }

    #[inline]
    pub fn read(&self, at: usize, into: &mut [u8]) {
        let mut source = ptr::with_exposed_provenance::<u8>(self.address(at, into.len()));
        let (words, tail) = into.as_chunks_mut::<8>();
        for word in words {
            // SAFETY: each byte-aligned word lies inside the checked readable page.
            *word = unsafe { source.cast::<UnalignedWord>().read_volatile() }
                .0
                .to_ne_bytes();
            source = source.wrapping_add(8);
        }
        for byte in tail {
            // SAFETY: the tail lies inside the same checked range.
            *byte = unsafe { source.read_volatile() };
            source = source.wrapping_add(1);
        }
    }
}

// Memory that a peer, or a second mapping in this program, may change at any time. Every access is an
// instruction in `asm`, so no race with it is a data race between Rust accesses.
#[derive(Debug)]
pub struct SharedMemory {
    base: usize,
    bytes: usize,
}

impl SharedMemory {
    // No Rust object lies here: an image ends below it, and the first stack and the kernel's
    // placements lie above it.
    pub const WINDOW: Range<u64> = 0x8000_0000..0xc000_0000;

    pub fn mapped(base: u64, bytes: usize) -> Option<Self> {
        let end = base.checked_add(bytes as u64)?;
        (base >= Self::WINDOW.start
            && end <= Self::WINDOW.end
            && base.is_multiple_of(align_of::<u32>() as u64))
        .then_some(Self {
            base: base as usize,
            bytes,
        })
    }

    // A second view, of `bytes` bytes from `at`.
    #[must_use]
    pub fn part(&self, at: usize, bytes: usize) -> Self {
        assert!(
            at.is_multiple_of(align_of::<u32>()),
            "unaligned part of shared memory"
        );
        Self {
            base: self.address(at, bytes),
            bytes,
        }
    }

    fn address(&self, at: usize, length: usize) -> usize {
        assert!(
            at <= self.bytes && length <= self.bytes - at,
            "access outside shared memory"
        );
        self.base + at
    }

    fn word_address(&self, at: usize) -> usize {
        assert!(
            at.is_multiple_of(align_of::<u32>()),
            "unaligned shared word"
        );
        self.address(at, size_of::<u32>())
    }

    pub fn load(&self, at: usize) -> u32 {
        let address = self.word_address(at);
        let value;
        // SAFETY: the word lies in the window, where a load reads shared memory or faults.
        unsafe {
            asm!(
                "mov {value:e}, dword ptr [{address}]",
                address = in(reg) address,
                value = out(reg) value,
                options(nostack, preserves_flags),
            );
        }
        value
    }

    pub fn store(&mut self, at: usize, value: u32) {
        let address = self.word_address(at);
        // SAFETY: the word lies in the window, which holds no Rust object, so the store changes
        // shared memory or faults.
        unsafe {
            asm!(
                "mov dword ptr [{address}], {value:e}",
                address = in(reg) address,
                value = in(reg) value,
                options(nostack, preserves_flags),
            );
        }
    }

    pub fn read(&self, at: usize, into: &mut [u8]) {
        let source = self.address(at, into.len());
        // SAFETY: the source range lies in the window, the target is `into`, and the direction flag
        // is clear on entry to `asm`.
        unsafe {
            asm!(
                "rep movsb",
                inout("rcx") into.len() => _,
                inout("rsi") source => _,
                inout("rdi") into.as_mut_ptr() => _,
                options(nostack, preserves_flags),
            );
        }
    }

    pub fn write(&mut self, at: usize, bytes: &[u8]) {
        let target = self.address(at, bytes.len());
        // SAFETY: the target range lies in the window, which holds no Rust object, the source is
        // `bytes`, and the direction flag is clear on entry to `asm`.
        unsafe {
            asm!(
                "rep movsb",
                inout("rcx") bytes.len() => _,
                inout("rsi") bytes.as_ptr() => _,
                inout("rdi") target => _,
                options(nostack, preserves_flags),
            );
        }
    }
}

#[panic_handler]
fn panic(_: &PanicInfo<'_>) -> ! {
    fault_with(PANICKED)
}
