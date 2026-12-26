# Architecture

Limine boots Bedrock under UEFI on x86_64 in QEMU or VMware Workstation. The boot processor
brings up the other processors before the first user address space fixes the online set.
`docs/roadmap.md` holds the plan and `docs/decisions.md` the reasons behind individual choices.

## 1. Crates and the unsafe rule

The repository is one Cargo workspace with five kinds of crate.

| Path | Builds for | `unsafe` | Holds |
|---|---|---|---|
| `wost/` | `x86_64-unknown-none` | allowed | boot glue, ports, MMIO, paging, VT-d, interrupt entry, context switch, locks |
| `kernel/` | `x86_64-unknown-none` | `#![deny(unsafe_code)]` | the kernel binary: policy, drivers, scheduler, ABI, filesystems |
| `libs/*` | host and kernel | `#![forbid(unsafe_code)]` | hardware-free `no_std` encodings and arithmetic, tested on the host |
| `xtask/` | host | `#![forbid(unsafe_code)]` | build, image, QEMU and VMware runners, the gate |
| `witness/` | `x86_64-unknown-none`, ring 3 | allowed in `witness/rt` only | the ring 3 witness, the box and network programs and their runtime |

`wost` is the only kernel crate that writes `unsafe`. Its exports are safe functions and types, and
each one must leave no way for any safe caller, including a wrong one, to reach undefined behaviour.
Where a safety argument needs arithmetic, the arithmetic lives in a `libs/` crate and `wost` keeps
only the lock and the instruction: `libs/port-space` decides which ports a claim covers, and
`wost/src/arch/x86_64/port.rs` holds the registry and executes `in` and `out`.
`libs/net-core` holds the Ethernet, ARP, IPv4, ICMP, UDP and TCP wire formats and, for TCP,
sequence numbers, a byte ring, out of order ranges, keyed initial sequence numbers and the
connection. A connection is a value with no reference in it: each call takes the time and the bytes
of one ring. `receive` returns the ACK or reset to send at once, `transmit` decides everything else
that is sent, and `next_deadline` asks the same function that `transmit` obeys.

`net_core::stack::Stack` is one tenant's whole network state: its interface, key, connections,
listeners, UDP sockets, neighbours and counters. It holds no reference and no global exists, so a
service keeps one value per tenant. A stack starts from the constant `Stack::VACANT` in memory of its
own, and `start` fills it in place, because its tables are too large to move about. The caller owns the
buffers, one `Storage` array per stack, and passes it to each call. Each connection has a fixed send
and receive range in it, and each UDP socket and pending echo has fixed packet slots.

| Table | Size | When full |
|---|---:|---|
| Connections | 64 | the longest closed one in FIN-WAIT-2 or TIME-WAIT goes; with none, `connect` is refused, a SYN is dropped and the last ACK of a handshake is ignored while its record lives |
| Listeners | 4 | `listen` is refused |
| Half-open records of a listener | 128 | the oldest goes |
| Accept queue of a listener | 32 | a SYN is dropped, and the last ACK of a handshake is ignored while its record lives |
| UDP sockets | 8 | `bind` is refused |
| Datagrams of a socket | 16 in, 8 out | an arriving one is dropped; a send takes the place of the oldest whose neighbour is silent, or is refused |
| Neighbours | 32 | an unused or refused entry goes, then the oldest answer; while 16 are being asked for, a frame to another address that needs asking is lost |
| Answers to send | 64, and 4 echoes | the answer is dropped |

`receive(now, frame, storage)` checks a frame, updates state and queues at most one answer. Every
drop is counted by cause. A segment goes to a connection, then a half-open record, then a listener,
and otherwise draws a reset. A datagram to an unbound port draws an ICMP port unreachable. Resets
with unreachables, and echo replies, each have their own budget a second of 64 to 127, drawn from
the key. `transmit(now, storage, out)` writes one frame: queued answers first, then ARP requests,
then one frame from the next connection, socket or listener in turn. A service calls it until it
answers `None` and may then sleep until `next_deadline`. The service learns of progress by reading a
connection's status, and nothing calls back.

An answer goes to the hardware address its frame came from, so a forged source starts no address
lookup. Everything else resolves its next hop first. A connection or datagram waits while the stack
asks three times, a second apart, and holds back nothing else. After that its frames are lost for
five seconds and its own timers decide. An answer serves for 60 seconds. The next use asks again
and goes to the old address until the answer comes or the asking ends. An address learned from a
request sent to us serves only until the first use has asked for it.

Closing a connection ends its handle at once. What was written still goes out, but unread bytes, or
bytes that arrive later, reset it. A closed connection that has not ended after 180 seconds is
reset, whatever its peer answers, or after 240 in TIME-WAIT. `reset_connections` ends all of them,
closed by their program or not. Unbinding a socket ends its handle too, and its port is free once its
accepted datagrams have gone. The network program runs one stack for each tenant, and no kernel crate
depends on `net-core`.

The kernel uses `deny` rather than `forbid` because `wost::entry!` expands
`#[allow(unsafe_code)]` boot glue into the binary crate. That glue, `kernel/linker.ld` and
`kernel/build.rs` stay in the binary crate because a linker may drop `#[used]` statics in an rlib.
Architecture-specific code lives under `arch/x86_64/` and is reached through `arch::current`.
`wost/src/boot/limine_glue.rs` and the request statics that `wost::entry!` expands are the only
code that names the boot protocol; the kernel sees a `wost::boot::BootInfo`. `README.md` lists
the library crates.

## 2. Boot and handoff

The kernel is an ELF64 executable linked at `0xffffffff80000000` with `code-model=kernel` and
`relocation-model=static` (`.cargo/config.toml`). It is not relocatable, so Limine loads it at its
link address and there is no KASLR. `kernel/linker.ld` declares six `PT_LOAD` segments, one per
protection class: text, read-only data and writable data, each for the entry enclave and for the
rest of the kernel. The image is therefore W^X from its first instruction. Limine's requests sit in
a kept `.requests` section, and `.bss` is `NOLOAD` at the end of the writable segment.
The linker refuses orphan sections, and `xtask/src/elf.rs` reads every linked kernel back: it
requires each loadable segment in the higher half, page aligned and disjoint, the entry inside
an executable one, no writable and executable segment, `.bss` costing no file bytes, and `.text`
and `.requests` loaded.

`cargo xtask image` writes `target/bedrock.img`, a 64 MiB raw disk with an MBR and one FAT32 EFI
system partition from LBA 2048. It holds `/EFI/BOOT/BOOTX64.EFI` (the vendored Limine in
`boot/limine/`), `/boot/limine/limine.conf` and `/boot/wizard-kernel.elf`. Limine hands the
kernel `/boot/loader.bin` and `/boot/witness.elf` as modules.

The kernel requests Limine base revision 4 and refuses to continue without it. `BootInfo`
carries the boot memory, the framebuffer, the image's physical address, the RSDP and the modules,
each as a `Result`, so a missing answer is a typed refusal. The direct map offset must be a
page-aligned base in the canonical higher half.
The boot memory is one `wost::boot::BootMemory` holding the memory map and the direct map offset.
`wost::boot` builds it once from the bootloader's answer, and it is neither `Copy` nor `Clone`.
Only it opens `EarlyFirmwareMemory`, and `mm::init` consumes it, so a `MemoryMap` or `DirectMap`
built anywhere else starts no allocator and reads no firmware memory.
`libs/memory-map` accepts 1 to 128 regions and refuses a larger map whole. An unknown region kind
is treated like a reserved one: never allocated and never direct-mapped.

`wost::boot` adds one region of its own to the map, the crash log: 16 KiB of the largest usable run
below 4 GiB, as the memory kind `CrashLog`. That kind is direct-mapped, never allocatable and never
open to a device mapping, and it wins over the usable region it lies in. The address is the most
aligned one in the middle half of the run. Firmware and the bootloader allocate near the ends of a
run, at least a quarter of it away, and a run whose ends move by a few pages between boots almost
always gives the same address. A machine with no usable run of 16 MiB, or with 128 regions already,
has no crash log and says so.

`kernel_main` and `boot_continue` in `kernel/src/main.rs` run this order:

1. `iommu::secure_handoff` clears Bus Master Enable on every PCI function and checks the platform
   DMA contract (section 8). The serial log and the framebuffer console come up, and only then
   does a refused handoff panic, so the reason is visible.
2. `segment::init` and `trap::init` install the boot processor's static GDT and TSS and the IDT;
   `cpu::establish_control_state` sets the control registers and flags the kernel owns;
   `cpu::enable_protections` turns on the supervisor protections; `xstate::init` enables extended
   state.
3. `mem::init` starts the frame allocator. `crash::recover` reads the previous boot's panic, clears
   the crash log and arms it for this boot (section 5). `mem::init_paging` reads the ACPI interrupt tables,
   builds the kernel's tables, prepares the tables of the task stack window, rewrites PAT entry 1,
   activates the tables and moves the boot processor onto its entry area (section 3).
4. `iommu::discover` validates the DMAR, and the boot thread moves to a guarded stack through
   `task::continue_on_stack`.
5. `boot_continue` attaches the console's RAM shadow, masks every I/O APIC
   (`kernel/src/routing.rs`), surveys PCI and selects storage (`storage::survey_the_bus`) and lists
   tmpfs and devfs (`storage::survey_the_filesystems`).
6. `interrupts::start` silences the 8259 PICs, applies the speculation controls and chooses user
   isolation, starts the local APIC, calibrates the clock, checks that
   every interrupt source is masked or remapped, and only then sets the interrupt flag.
7. `random::seed` seeds the kernel's random generator (section 5), and `processors::bring_up` starts
   the other processors, which wait for their idle threads (section 3). The boot thread becomes a
   thread of the root world with the boot processor's idle thread, and boot stops if that idle
   thread cannot be made. The keyboard comes up polled, the I/O APIC mappings are released with
   every line still masked, its poller and the service worker start, the other processors' idle
   threads start, and `user::boot` spawns the ring 3 loader. The boot thread then blocks reading keys and
   draws each one.

Storage comes up before the clock is calibrated, so its bring-up waits use bounded spin counts. A
failed stage logs a typed reason and the boot continues with less: no paging keeps the bootloader's
tables, no guarded stack, clock or seeded generator keeps ring 3 closed, and no local APIC keeps
interrupts off.

## 3. CPU, traps and the syscall gate

Each processor has an entry area in the entry window, at `0xfffffe8000000000` plus 128 KiB per
processor (`wost/src/arch/x86_64/percpu.rs`). Page 0 is the entry page: its own address, the
processor's block, its table page and its paired-root route (state, full root, stripped root, task
stack top and transition stack top), all the entry assembly reads before it switches roots. It also
holds the current task, the trap depth and the held-rank word. A thread asks for these three with
interrupts on, when it can go on on another processor after any instruction. One load through `GS`
gives each, where the address of the block and a second load through it could give another
processor's answer. Page 1 holds the GDT and TSS. Above them, each over an unmapped guard page, sit
the 16 KiB transition stack and the double-fault, NMI and machine-check stacks, which the TSS names
as IST1 to IST3. Page 22 is the guard of the 32 KiB interrupt stack in pages 23 to 30. The entry
page, the tables and the four stacks below form the entry enclave a stripped root copies; the
interrupt stack is mapped in the full root only, so no stripped root maps it, which the stripped
root's leaf count proves. The block holds the interrupt stack top, the live frame, the owner of the
live interrupt exclusion and the last user root. Loading an area walks the live tables for the
interrupt stack's unmapped guard and its writable, non-executable pages before it publishes the top;
until then the top is zero.

The boot processor runs on a static entry page, static tables and one shared fault stack from the
first instruction of `boot::enter` until paging is active. `percpu::bring_up_boot_processor` then
maps its area from fresh frames and loads it: tables, `ltr` and `IA32_GS_BASE`. A second processor
takes the same two steps with its own index, the mapping on the boot processor and the load on
itself. Areas are never unmapped, only bring-up writes the window, and ring 3 never runs on a
processor without one. A stripped root copies the areas that exist when it is built, so building
the first one closes the set.

The GDT has seven entries: null, kernel code, kernel data, the two-entry TSS descriptor, user data
and user code (`wost/src/arch/x86_64/segment.rs`). Every code and data descriptor is written with
its accessed bit set, so the processor never writes a table that the stripped root maps read-only.

In ring 0 `IA32_GS_BASE` names this processor's entry page, and in ring 3 it is zero: every GDT
base is zero and `CR4.FSGSBASE` stays clear. An entry from ring 3 executes `swapgs`, and both paths
then execute `lfence`, so nothing runs ahead on the wrong base. The return to ring 3 executes
`swapgs` immediately before `iretq`. The NMI, double-fault and machine-check stubs do not trust the
pushed `CS`: they read `IA32_GS_BASE`, swap when it is not a kernel address and stop when it still
is not. Those three never resume, so the half-swapped `GS` they may interrupt is never returned to.
A switch loads the null `GS` selector between two `swapgs`, so only ring 3's zero base can clear.

The kernel requests Limine's MP response with x2APIC. After the clock is calibrated and before the
first user root, `processors::bring_up` (`kernel/src/processors.rs`) offers every other processor
Limine lists that the MADT also lists. Where the boot posture needs the buffer clear, a processor
whose APIC ID has nonzero sibling-thread bits (CPUID leaf 0xB) is left in the bootloader's wait
loop, because sibling threads share a core's buffers. The rest each get an entry area, a block and
a guarded 32 KiB stack through `percpu::start_processor`, and Limine jumps to `percpu::start_here`,
which copies the boot processor's PAT, loads the kernel root, its area and the IDT and moves to its
stack. There the processor sets its control state, enables the boot processor's protections,
extended-state components and speculation controls, refusing any difference, puts its local APIC
in x2APIC mode software-disabled, and runs the clock check (section 5). Only then does the boot
processor admit it to the online set with `percpu::admit`, and only once the processor sees that
admission does it turn interrupts on; one never admitted waits with them off. An admitted processor
configures its own local APIC with the boot vectors and its own one-shot timer, and halts with
interrupts on until its idle thread exists, answering the shootdown vector, the reschedule vector
and the stop NMI. It then flushes everything it cached before joining and enters its idle thread,
and from there schedules like the boot processor (section 5). The online set is the boot processor
and every admitted processor; building the first user root closes it. Its size is the `processors`
boot record, and the `ran` record counts the processors that have run a thread other than idle.

Every IDT gate is an interrupt gate, so a handler starts with interrupts off. Generated assembly
stubs push a zero error code where the CPU pushes none, so every frame has one shape, and join
one common entry in `wost/src/arch/x86_64/interrupt.rs`. It executes `cld`, executes `clac` when
SMAP is on, loads `KERNEL_DATA` into `SS`, saves every general register and calls `dispatch` in
Rust. `dispatch` reads the pushed vector, `CS` and `RSP` in place, copies nothing onto the thread's
stack and splits by the pushed `CS`.

A frame from ring 0 is trap context. `trap` raises the trap depth. When the depth was zero, the
vector is not NMI, double fault or machine check and this processor's interrupt stack top is set,
a naked trampoline stores the thread's stack pointer at the top of the interrupt stack, moves there
and calls the trap phase, and `pop rsp` returns to the thread's stack. Otherwise the phase runs
where the trap landed: a fault nested in trap code stays on the interrupt stack, and the three
paranoid vectors stay on their IST stacks. The phase copies the frame, records it as the live frame
and calls `on_trap` in `kernel/src/arch/x86_64/trap.rs`, which returns a `TrapExit` and matches on
a `TrapCause` decoded by `libs/trap-cause`:

- A breakpoint resumes.
- A page fault inside the user-copy routine resumes at its fixup (section 7).
- Any other fault in ring 0 is a kernel bug and panics with the vector, error code, `RIP`, `CS`,
  `RFLAGS` and `RSP`. A double fault, machine check or NMI is terminal from either ring, except
  that an NMI during a panic is that panic's stop request (section 5).
- The timer interrupt is acknowledged through an `EoiToken` minted from the live in-service bit. A
  spurious interrupt is not acknowledged, and a local APIC error panics. An unexpected vector
  panics, so a leaked legacy line cannot pass for something else.

A trap handler never logs, because the interrupted code may hold the console lock, and never
blocks or switches. The timer and reschedule vectors return `TrapExit::switch` when the scheduler
chose another thread; it refuses outside a trap, a frame that is not the live one, a ring 3 frame
and a frame with interrupts off, and every other outcome is `TrapExit::resume`. For a switch, the
phase runs `task::prepare` on the interrupt stack (route, `RSP0`, `CR3`, IBPB, extended state, `FS`
base and the exclusion owner) and returns the two switch words through the trampoline. Back on the
thread's stack, with the trap depth zero and interrupts still off, `task::switch_at_trap_exit`
checks that the interrupt holds at most `EXIT_SWITCH_BOUND` (1 KiB) of that stack, measured from
the pushed `RSP`, and runs the naked switch; the thread resumes there later and returns through
the assembly tail. The trap depth is therefore zero at every switch and belongs to the processor,
not the thread. An overflow of the interrupt stack hits its guard, and the fault becomes a double
fault on IST1.

A frame from ring 3 is handed to the thread it interrupted. An interrupt first runs `on_trap` as
above for its acknowledgement and clock work. Then the trap depth is zero again, and `dispatch`
wraps the frame in `UserRegisters`. It passes the number of a gate call to `on_user_call`, which
records it in the trace while interrupts are still off. It then mints a `ThreadContext`, sets the
interrupt flag and calls `on_user_entry` with `UserEntry::Call` (the `0x80` gate), `UserEntry::Fault(cause)` or
`UserEntry::Interrupted`. The handler runs as that thread on its own kernel stack, with the
frame at the stack top: it may allocate, block and be preempted. `UserRegisters` reads `rax`,
`rdi`, `rsi`, `rdx`, `r10`, `r8`, `r9`, the vector, `RIP`, `RFLAGS` and `RSP`, and
`set_return` writes `rax`; nothing else in `wost` writes a ring 3 frame. A call is served, a
fault retires the program, and an interrupt lets the scheduler preempt the thread
(`thread::preempt`).

When the handler returns, `dispatch` clears the interrupt flag and validates the return: exact
user selectors, a `RIP` below `USER_END` that is user-executable in the live tables, an `RSP`
below `USER_END`, and `RFLAGS` with `IF` set and only user flags (no `NT`, `VM`, `IOPL` or
reserved bits). The flag stays clear until `iretq`, so ring 3 resumes exactly the image checked.
A refused return calls `on_invalid_return`, which retires the program.

Ring 3 enters the kernel only through vector `0x80` (`native_abi::GATE_VECTOR`), the one DPL-3
gate.
`cpu::enable_protections` clears `EFER.SCE` and `IA32_SYSENTER_CS`, so `syscall` and `sysenter`
fault, and `task::enter_user` refuses while either is set. The calls are in section 6.

`cpu::establish_control_state` and `cpu::enable_protections` run after the IDT is installed, so a
bad bootloader mapping becomes a reported fault. The first sets `CR0.NE`, `CR4.MCE` and `CR4.TSD`,
clears `CR0.EM` and `CR4.DE`, `PGE`, `PCE` and `FSGSBASE`, writes zero to `IA32_TSC_AUX` where
`RDTSCP` or `RDPID` exists, and resets `RFLAGS`; bits the kernel does not own stay as the bootloader
set them. With `PGE` clear no global translation survives a `CR3` load, so a shootdown's reload
flushes everything the bootloader's tables left. With `CR4.TSD` set, `RDTSC`, `RDTSCP`, `TPAUSE` and
`UMWAIT` raise #GP in ring 3 before they retire, and `RDPRU` raises #UD (AMD's documented behaviour,
unverified on AMD hardware here); the fault path retires the program and the kernel never emulates
them. Each task record carries the counter access of the space bound to it (`cpu::CounterAccess`,
set by `Binding::with_counter` and copied when the thread is bound, since a world's right is fixed
at creation), and every switch writes `CR4.TSD` for the arriving thread when it differs, reading no
world state, so the bit is clear in ring 3 exactly while a thread of a world with the raw time right
runs. `RDPID` cannot be trapped and reads the zeroed `IA32_TSC_AUX`. The second sets `CR0.WP` and
`EFER.NXE` and enables SMEP, SMAP and UMIP where CPUID reports them, arming the entry path's `clac`
with SMAP. Ring 3 requires NX; missing SMEP, SMAP or UMIP is logged and tolerated.

Extended state is saved eagerly on every switch into an area of the thread's task record sized from
`CPUID.0DH`, with `XSAVEC` where present and `XSAVE` otherwise (`wost/src/arch/x86_64/xstate.rs`).
`XCR0` enables the x87, SSE and AVX components the processor has, and a fresh thread starts from the
architectural zero image. Each switch also reloads the data selectors and the `FS` base. Without
extended state ring 3 stays closed. The kernel itself is built `+soft-float`.
The store's SHA-256 reader can use a whole-block compressor in `wost` once every
processor in the frozen set reports SHA, SSSE3 and SSE4.1. It saves and restores
the XMM registers it uses. Both the chunk and image digests are checked with
either compressor.

`libs/x86-cpuid` decodes `IA32_ARCH_CAPABILITIES` and decides the speculation posture; an absent
capability word never counts as immunity. Boot enables enhanced IBRS where it is offered. The
return to ring 3 executes `VERW` unless the capability word reports immunity to every flaw it
clears: MDS, TAA (or no TSX), the MMIO stale-data classes and RFDS.

Where CPUID enumerates IBPB (leaf 7 `EDX[26]` or leaf `0x80000008` `EBX[12]`), `task::prepare`
issues it whenever the arriving thread's user root differs from the last user root this CPU ran.
A kernel-only thread leaves that record alone, and releasing an address space clears it, so a
recycled root frame still counts as a new space.

`apply_speculation_controls` in `kernel/src/interrupts.rs` chooses one user isolation mode per boot:

- Shared: a user address space copies the kernel's top-level entries. This needs an affirmative
  `RDCL_NO` or the exact QEMU TCG hypervisor tuple.
- Paired: each user space is a pair of roots. The full root holds the user mappings and the
  kernel half. The stripped root shares the user subtrees and maps only the entry enclave: the
  `.kpti.*` linker sections holding the entry text, the IDT and the entry flags, and every
  processor's entry area, with its entry and table pages read-only.
- Closed: neither is available, and ring 3 never opens.

Under paired roots the entry assembly loads the full root before any Rust runs, and the exit path
loads the stripped root after its last secret access and a scrub of the transition stack. Nothing
that uses the fault stacks resumes. Processors with PCID and INVPCID can retain translations
across these two loads. The route validates the root and tag together before each transition.
Other processors flush on each `CR3` load. An exception or NMI inside the transition window writes
`wost: kpti stop` to COM1 and halts the machine. The self-test kernel forces paired roots.

## 4. Memory

`wost::mm` owns `Frame`, `Segment` (a contiguous run) and the allocator lock; `libs/frame-space`
owns the bitmap search, two bits per frame. Only memory the bootloader marks usable is managed, up
to a 16 GiB ceiling (`wost::mm::CEILING`); RAM above it is reported and ignored. Releasing a
foreign or free frame is a visible refusal.

A free frame always holds zeros. `mm::init` zeroes every managed frame before it seeds the bitmap,
and every release zeroes its frames before they go free: a `Frame` or `Segment` drop (kernel,
table, heap and DMA frames), a sealed run's release and an arena frame's release or dissolve. No
allocation path zeroes again, and a frame crosses from free to its next owner, and back, holding
only zeros. Freeing costs one write of every byte freed; the boot pays one pass over managed
memory. The crash log is the one run of usable RAM that is not zeroed there, and it is not a managed
frame: `wost::mm::crash_log::take` hands it out as one value at a time, and `commit` gives it back.

Every managed frame has one 8-byte record (`libs/frame-space` `Record`, `wost/src/mm/table.rs`),
carved at `mm::init` from the first contiguous run large enough. It names the owner (free, kernel,
page table, device, or one arena with the frame's kind: object, data or table) and whether the
frame is writable or sealed. Every allocation sets the record and every release checks and clears
it, so a frame freed by the wrong path stops the kernel.

A frame's cache colour is its frame number modulo the colour count, read once at `mm::init` from
`CPUID` leaf 4 (leaf `0x8000_001D` on AMD) by `libs/x86-cpuid`. The allocator keeps free counts per
colour and searches the bitmap under a colour mask. One leaf lock covers the bitmap, the pool and
the arena nodes, so the counts always agree.

Arenas (`wost/src/mm/pool.rs`) hold per-colour reservations, not frames. `pool::reserve_root`
reserves all but a margin of each colour once, `pool::donate` moves reservation from a live parent
to a new child whose mask lies within the parent's and never takes what the parent's earmarks
promised, and a refusal changes nothing. For each colour the unused reservations never exceed the
free frames, so the kernel's own allocations take only unreserved frames and a reserved frame can
always be taken. An operation calls `pool::earmark` first and then takes `ArenaFrame`s that cannot
fail; each arrives zeroed and is zeroed when released. `pool::dissolve` scrubs a bounded prefix of
the arena's surrendered list outside the allocator lock. It frees the scrubbed frames under the
lock and returns the reservation to the heir when no frames remain charged. A two-level bitmap
finds an available arena slot under the same lock. One word names full groups and each group holds
64 occupied or retired slots. Every `ArenaId` includes the generation. The last generation
retires its slot. Each node counts its `ArenaFrame` and `SealedFrame` tokens, and dissolve refuses
with no change while that count or an earmark is not zero, so no safe handle reaches a frame it
frees. A holder ends a token either by
releasing it (zeroed and credited at once) or by `surrender`, which costs constant time and leaves
the frame charged. A surrendered frame's record turns `Surrendered`, still naming the arena, and
links the frame surrendered before it; the head sits in the arena's node. The frame's own bytes stay
untouched, since a processor may still walk a surrendered table. With no token left, those frames
are all the arena still holds, so dissolve follows only their links.

Kernel objects made for a world live in object pages (`wost/src/mm/slab.rs`). An `ObjectPage` owns
one arena object frame and holds `libs/object-pool`'s slot state, one borrow count per slot and the
objects. Slot state and objects change only through `&mut`; a `Hold` is a counted shared borrow of
one object, and a borrowed object can be neither removed nor reached mutably, and its page cannot
close or surrender. A closing page forgets its live objects and zeroes the frame; a surrendered page
forgets them and leaves the frame to dissolve. An object is built in its slot, so no large value
crosses a kernel stack: `insert_with` writes the value its closure returns straight into the slot,
and `insert_blank` copies a `Blank` constant there (a directory node, a handle block, a memory
block, a space's records). `drop_in_place` ends an unborrowed object's life in the slot state and
drops it where it lies, so an object whose drop wipes a secret, as a world record does, never leaves
a copy on a stack. A kernel `Pool` (`kernel/src/arena/pool.rs`) keeps one object type of one arena
behind a leaf lock: its pages sit in a `Directory` (`kernel/src/arena/directory.rs`), a radix of
64-way nodes that are themselves object pages and whose depth grows with the highest ordinal, up to
four levels. A `Local` names an object by page ordinal (22 bits), slot (10 bits) and generation. A
pool earmarks one page and a full directory path for each object it may create, takes those frames
before its lock and releases what it did not use. It keeps one empty page; any other page that
empties closes, and its ordinal keeps the least generation above every one the page issued, so a
reused ordinal never repeats a generation and an exhausted one retires.

The world registry (`kernel/src/world/registry.rs`) has one entry per arena node: the generation, a
word with the world's state (Free, Live, Dying, Closed), the record pool that holds
the world's record in its own arena, and the world's clock (section 6), which threads and queues of
the world resolve by node and generation without holding the record. A `NodeRef` is the node index
and its arena generation. After the generator is seeded, `world::start_root` draws the root world's
key from it, reserves the root arena with a margin of 1/32 of each colour and publishes the root
world. Preparing any world starts its clock on a time page from its own arena, and the record
leaving the registry stops it.

A world record holds its key, its stream, its counter access (`Raw` only for the root and for a
child whose creator holds it and grants it), its path of at most 16 ancestors, its colour mask, its
limits (descendants, threads, handles per table) and, under its life lock (rank `Object`), its
remaining budgets and a bitmap of descendant arena slots. The root can delegate 2,047 of the
2,048 slots. Each bitmap occupies 256 bytes independent of population.
A membership lookup checks the registry generation while holding the life lock.
Detach and creation rollback clear each ancestor's bit before the slot becomes reusable.
A world closes only after its descendant set empties, preserving their scheduling paths.

A dying world's bitmap can only shrink. Teardown skips empty words and reads each populated word
again under the life lock. It captures the generations of the remaining members under that lock
and releases it before killing any of them. A replacement in the same slot has a different name.

Another world is reached only under a pin (rank `Pin`, below every object lock). The pin
disables interrupts and publishes the world and generation in the current processor's slot. It
then rechecks admission and generation before taking its hold, which it drops before clearing the
slot. A pin serves one bounded step and answers `DEAD` when admission fails. A world's own threads
and the reaper hold its record without a pin while it is Live or Dying.

`world::create` (`kernel/src/world/create.rs`) runs the `libs/world-tree` creation protocol: debit
the parent's budgets and donate the child an arena of the requested frames per colour in a mask
within the parent's; build the record in its slot with a zero key, then write a key drawn from the
generator, never from the parent, into the slot through a hold (nothing reads the key before the
publish, so the zero is never seen);
enter the child into each ancestor's set, nearest first; then publish it Live under its own life
lock, refused unless every ancestor is Live. A dying world's teardown reads each member under
that member's life lock after the world turned Dying and leaves one it finds unpublished, whose
publish then sees the dying ancestor and refuses, so either the kill finds the child Live or the
child never lives. A refusal, the
publish's included, removes the child from every set it joined, credits the parent (or, once the
parent can no longer be pinned, its nearest ancestor still holding a set) and dissolves the arena
back, so nothing changes.

`world::kill` turns a Live world Dying under its life lock, so no child joins it after, stops its
arena from earmarking or donating, and hands it to the reaper. The teardown
(`kernel/src/world/teardown.rs`) kills every descendant in its frozen set, each of which tears
down by itself; wakes its threads through the list that links them in their records, each of which
retires at its next return to ring 3, and takes every mapping of its memory objects out of other
worlds' spaces, waiting at most for the operation that has such a space out and the records it
then takes down; waits until the reaper has released every thread, record and stack, every
process's own teardown has released it and no spawn into it is in flight; repoints every record
that still names one of its forwarded endpoints, while other worlds can still pin it; ends every
memory object it still has, those in transit included; waits for descendant detach; publishes Closed and waits for any slot that
names its node and generation; once no hold borrows the record, holds it alone (`hold` and
`unpublished` read the state under the record pool's lock and refuse Closed, and the creator's
holds touch only Free worlds), leaves every ancestor's set and only then credits the
nearest ancestor still holding a set with its own slot and unspent budgets, releases every object
page, drops the record in its slot and bumps the node's generation; and then dissolves the arena,
taking up to 512 surrendered frames at a time. A single dissolver pins the prefix, releases the
frame lock to zero the contents, then reacquires it to credit the nearest Live ancestor.
Each frame stays taken until the credit. The recipient is chosen again for each chunk. Only descendant detach can delay an ancestor's closure.
A descendant still dying returns its own share when it detaches, so each set holds at most the
members its world's budget paid for at every instant.

The heap (`wost/src/mm/heap.rs`) addresses frames through the direct map. Requests up to 2048
bytes go to eight slab classes from 16 bytes (`libs/slab-layout`); larger ones take whole frames.
Slab frames are never returned. Nothing may allocate before `mem::init`, and the heap refuses to
run while the trap depth is non-zero, so nothing allocates in a handler that may have interrupted
the allocator.

Memory that ring 3 or a device can write has its own type, `mm::USegment`, which admits only
plain-data copies, and `map_user` takes only a `USegment`. `USegment::zeroed` is the only way to
make one: it zeroes the `Segment` it consumes, which the kernel may have written, and refuses a run
it cannot clear, so ring 3 sees only zeros and the bytes the kernel writes afterwards.
`DmaSegment::zeroed` is likewise the only way to make memory a device reaches, so a device-read
mapping exposes only zeros and what the kernel wrote since.

`wost/src/arch/x86_64/paging.rs` owns every table write, over the encoding in `libs/x86-paging`. No
mapping call takes a bare physical address: `map_owned` consumes allocator frames and refuses to map
them executable, `map_boot` takes a `BootRegion` the boot map covers, only before activation and,
for allocatable memory, only at its direct-map address, `map_device` takes an admitted device range
and `map_user` takes a `USegment`, which it refuses to map executable. Executable user bytes come
only as a `SealedSegment` through `map_user_sealed`, which refuses `WRITABLE`, or as a sealed arena
frame through `map_frame` (`paging/user.rs`), which maps one arena data frame by reference: a
writable one never executable and a sealed one never writable, counted in the frame's token until
`clear_frame` removes that leaf. Programs load only through `map_frame`. The kernel half has two
kinds of executable leaf: the image's text, and the code of loaded extensions, which only
`map_code` maps (`paging/code.rs`, section 6). A program's space is made
by `for_user` or `for_user_isolated` from an earmark of its world, and `map_frame` takes every table
it links from an earmark too: each is an arena frame of kind `Table`, held by the space and returned
zeroed to that arena when `reclaim` empties it, so a shortage is a refusal of the earmark before
anything changes. An `Unmap`, and a refused fill's undo, end with `prune`: every table under the
range that no entry uses any more is unlinked in the same flush as the leaves, and the `Pruned`
token returns those frames to the arena only after that flush is waited for (a token dropped
unwaited surrenders them), so mapping and unmapping at fresh addresses never grows a space's tables.
`user_root_tables` and `x86_paging::tables_for` bound what each needs. A space dropped unreclaimed
surrenders its table tokens, and their frames stay charged until the arena dissolves. Every path
ends in `map_range`, which refuses a writable and executable flag set and preflights the whole
range, refusing it before any write unless every target is absent. It then links every table the
range needs before it writes any leaf, so a refusal for want of a table leaves only empty tables,
which stay with the space until reclaim, and no translation another processor could hold. `map_user`
also refuses a range outside the user half in every space. RAM mappings keep the direct map's
write-back type.

`unmap` returns a token that owns the frames until the TLB is flushed everywhere. Ownership of a
mapped frame is page-table software bit 9 (`Flags::OWNED`), and large pages are never split. Every
entry is read and written as one atomic word, so a walk on one processor, the hardware walker and an
update on another never tear. A clear executes `invlpg` when a walk of the current `CR3` reaches
that slot, and then asks the other processors that may hold the translation through a shootdown
(below). `activate` walks the candidate tables for its own code, stack, direct map and every
framebuffer and firmware byte handed out at boot before writing `CR3`, and refuses while NX is off
or a higher-half top-level entry is user-accessible. The kernel space is private to
`kernel/src/mem.rs`, which exports operations on it and never the `AddressSpace`. Activation
reserves the top-level entries of the device window, the code window and the entry window, and no
higher-half top-level table is made afterwards, so every user root shares one kernel topology.

The image is mapped by linker-symbol class, the entry enclave included. The direct map, at the
bootloader's offset, covers usable memory, bootloader and module memory, and the framebuffer and
ACPI memory in whole pages, and never reserved ranges or device holes. Usable memory is mapped
with one 4 KiB leaf per frame and the rest with 2 MiB pages wherever alignment allows. Every
direct-map leaf is non-executable, the image's frames included, and `activate` refuses a usable
frame without its own 4 KiB writable leaf.

W^X holds per frame. Sealing a frame (`USegment::seal`, `ArenaFrame::seal_batch`) consumes its only
handle, marks its record sealed and rewrites its direct-map leaf read-only, the one present entry
that ever changes in place (`paging/direct.rs`). A sealed frame becomes writable again only when it
is released. The record goes free first, then the leaf turns writable, then the frame is zeroed.
Each batch rewrites up to eight arena leaves before one kernel shootdown. Every `mm::Sealing`
in the batch carries the same flush, including prior mapping barriers. Pending frames can
be read but cannot be mapped writable or executable. The object merges its batches, waits
after dropping the lock and then finishes each seal. A release back to writable needs no
remote flush. A write through a stale read-only entry faults, and `paging::stale_kernel_write` finds the
live leaf writable and resumes.

Each processor can retain six PCID pairs for paired address spaces. Tag zero serves the kernel and
shared user roots. A pair is keyed by a non-repeating space identity, even if its root frames are
reused. When a slot is assigned, the processor publishes the identity before invalidating the
stripped tag and loading the full tag with a flush. Both entry and exit may then retain the tags.

A user-half clear queues both tags on every processor that published the space, including
processors that have switched away. For untagged roots it queues a flush on processors that have
the root loaded. A kernel-half clear or direct-map downgrade queues every context on every online processor.
A clear fences before reading published owners, so a processor missed by the scan must flush
during a new assignment before it can use the space. The requester queues each flush before
advancing the global acknowledgement generation and sending the shootdown vector. The handler
reads that generation, drains its queue, then records the acknowledgement. With PCID off it
reloads `CR3`. The queues hold tag masks, so they never refer to a retired space or its tables.

A processor's idle task keeps the user root it finds loaded (`Task::borrow_roots`). The switch to
it loads nothing and leaves the root published, so the thread it replaced resumes there without a
`CR3` load and every flush for that space still reaches the processor. Any other kernel thread
loads the kernel root, and a switch from the idle task to anything but the same space loads the
kernel root before the publication changes. A task that borrows is refused every user copy. No
binding pins a borrowed root. `AddressSpace::reclaim` therefore queues a return request on each
processor that publishes the root and waits for the acknowledgements before any table goes back.
The handler loads the kernel root if the running task borrows. An unreclaimed space surrenders its
tables to its arena, so world teardown recalls every borrowed root with `paging::recall_borrowed`
before the arena dissolves.

A `Flush` completes once each target has acknowledged its generation. `Unmapped::release` waits
before returning its frames. A token may be dropped once its flush has settled. `Flush::wait` needs
interrupts on and no spin lock held. The device ledger keeps a retiring range until the caller
waits outside the kernel space lock and hands the token to `release_device`. Parked processors take
kernel-half shootdowns.

| Address | What |
|---|---|
| `0xffffffff80000000` | kernel image |
| bootloader's offset | direct map of physical memory |
| `0xffffff0000000000` to `0xffffff0100000000` | device window: MMIO, uncached and never executable |
| `0xffffff4000000000` to `0xffffff4040000000` | code window: 8 places of 64 KiB for each arena, for the code of extensions |
| `0xfffffe8000000000` | entry window: one 128 KiB entry area per processor (section 3) |
| `0xfffffe0000000000` | stack arena: the boot thread's stack, then the task stack window 1 GiB up |
| below `0x0000800000000000` (`USER_END`) | user half; mappings end one page lower (`USER_MAPPING_END`) |

Kernel stacks are 32 KiB above an unmapped 4 KiB guard, laid out by `libs/stack-layout`: the boot
thread's at the base of the stack arena, every other thread's in a slot of the task stack window
(section 5). A stack inside the bootloader's 2 MiB direct map cannot be guarded, which is why the
boot thread leaves the bootloader's stack. Each `TSS` or switch write of a stack top re-walks that
stack's leaves in the loaded `CR3`. Every map and unmap call refuses the entry window, so the guard
pages under the entry and fault stacks stay absent.

## 5. Threads, scheduling, locks and time

`wost/src/arch/x86_64/task.rs` owns a thread's switch record and the context switch, a private
naked function that saves callee-saved registers and swaps stacks. A `Task` is one record frame
(saved stack pointer, extended state, FS base, bound roots, exclusion ledger, thread-lock ranks)
and a guarded 32 KiB kernel stack of eight frames, all taken from the thread's world arena and
mapped into a slot of the task stack window (`paging/stack.rs`), whose page tables are built at
boot for as many slots as memory could ever fill. The boot thread alone has a static record,
because it runs before any arena exists. Each record has an `on_cpu` flag: a claim sets it before
a switch, and the next thread on that processor clears it once the switch is done. No claim,
binding, retirement or release succeeds while it is set, so no processor reaches a record or
stack another still stands on. Every switch passes through `task::prepare`, which installs
`RSP0`, the address-space root, extended state and `FS_BASE` for the next thread.

`kernel/src/thread.rs` is the policy. A thread is an object in its world's thread pool (kernel
threads in the root world), named by world, index and generation, with its name, entry, owner, a
`libs/wake-state` wake word and its scheduling links. Each processor has its own run queue and idle
thread behind a run-queue lock. Each CPU prepares group storage before admission.
`libs/service-tree` orders sibling subtrees by service in nanoseconds, with local work as
one peer. A waking branch retains debt and starts at least at its parent's service floor.
Each world has its own ready list, weighted average and 3 ms EEVDF slices. The dispatch
decision is outside the slice. Sleepers share one deadline list per processor.

`WorldInspect` can sum the completed service intervals across CPUs, one run queue at a
time. This is a cumulative sample, with no simultaneous snapshot across processors.
Each charge updates every ancestor. A departing child leaves its contribution in the
parent. The new generation of a reused slot starts at zero. Cached file turns compete
for service but add no sectors to the reported read count.

`WorldMetrics` reads what a world did, which `WorldInspect` does not report
(`kernel/src/world/tally.rs`). Each processor has one cache line per arena node, so a count is one
atomic add to a line that no other processor normally writes. The lines take 2 MiB of zeroed memory
for 2048 nodes on 16 processors, and a node's are cleared before its next world is published. A read
sums them one processor at a time and takes no lock for a count. The record is version 1.

| Field | Counts |
|---|---|
| calls | entries through the `0x80` gate, at entry, so the reading call and one that never returns are in it |
| faults | faults taken in ring 3, those the kernel resolves included |
| interrupts | interrupts of any kind taken in ring 3; one that arrives during a call or a guest's run is not counted |
| operations | submissions taken off the world's rings, refused ones included. Each posts one completion, so completions have no field |
| messages and bytes sent | messages, calls and replies the kernel accepted from the world, and their payload |
| messages and bytes received | messages, calls and replies the kernel delivered into the world's buffers, and their payload |
| threads, processes | records that exist now, an ended one included until the reaper frees it |

Bytes are channel payload alone: no descriptor, no moved handle and no copy by another operation. A
sent message or reply is counted before anyone can read it, a received one before its read
completes, and a call at entry. So a program that has received a message finds in the record
everything its sender did up to that send. Counts cover the world alone, never its descendants, and
a clone starts at zero.

A world handle enters only its own world or an ancestor's, so only those read the record. They get
every field that the world's own programs cause. Interrupts include those for other worlds' devices
and timers, so the root alone gets that count. For any other reader its flag is clear and it is zero.

The trace (`kernel/src/trace.rs`, over `libs/trace-ring`) keeps the last 1024 events of every
processor, always on. Each processor has one 32 KiB ring in zeroed kernel memory, and a full ring
overwrites its oldest record. A record is four little-endian words: the kind (bits 0 to 7), the
processor (8 to 15), the world's node (16 to 31) and the thread's place in its world (32 to 63);
the time; and two arguments. A ring holds the processor's own counter as the time, and a read turns
it into nanoseconds of the kernel's clock. A name in the table is a node in bits 32 to 47 over a
place in bits 0 to 31. Generations are left out, so a name can return after its world, thread or
process ended.

| Kind | Event | First | Second | What it tells |
|---:|---|---|---|---|
| 1 | context switch, by the thread that comes in | name of the thread that leaves | threads still ready on the queue | who holds a processor, and who waits for it |
| 2 | gate call from ring 3 | call number | 0 | the last thing a stuck or dead thread asked for |
| 3 | fault in ring 3 | vector, with the error code from bit 32 | address of a page fault | why a program died, or why it is slow |
| 4 | interrupt | vector | 1 if it met ring 3 | a storm, or a device or timer that went quiet |
| 5 | world created | its node | its parent's node | whose node this is from here on |
| 6 | world killed | its node | 0 | where its teardown started |
| 7 | world ended, its frames given back | its node | 0 | how long the teardown took |
| 8 | process started | its name | 0 | whose threads follow |
| 9 | process ended | its name, with the `Wait` kind from bit 48 | the `Wait` detail | how it ended |
| 10 | flush still waiting after 2^20 counter ticks, once for each wait | processors that have not answered, by bit | 0 | which processor holds up a revocation or an unmap |

A translation shootdown, a stop request and a fault in ring 0 leave no record. The first would fill
the rings, and the panic report covers the other two.

A processor's ring has one writer. A record chooses the ring, reads the counter and writes with
interrupts off. So the thread cannot move to another processor between the choice and the write, and
no interrupt handler can write in between. Exception handlers do not record: a ring 3 fault is
recorded by the thread that took it, once it runs with interrupts on. Gate calls are the most
frequent event, so a world that makes many cheap calls soon fills the ring of its processor with
them. A record takes no lock, allocates nothing and writes only its own processor's lines. Gate
calls, interrupts and switches are recorded where interrupts are off anyway (`trace::record_as`). In
a release build that is about 50 instructions, one `LFENCE` and one `RDTSC` among them. For the
rarer events `trace::record` turns interrupts off itself, which takes about 120 more and writes the
interrupt ledger of its thread.

A reader never stops the writer. The writer publishes how many records it has begun before it touches
a slot, and how many it has ended after. A reader takes the ended count, copies, and then reads the
begun count. A record whose slot had been taken again by then is dropped and counted as lost, so a
reader gets each record whole or knows that it is missing. A reader writes nothing in the ring.

The trace shows raw host time and what every world does and when. So one object names it, only the
kernel's bootstrap message hands it out, and the object cannot enter a world other than the root:
the handle has `READ` and `TRANSFER`, a move into another world is refused, and it has no
`DUPLICATE`. No record reveals a kernel address.

Every queue link, sleeper link and the running and idle threads are holds of the thread's record and
world, so a decision reaches each thread without the registry and its locks; a thread holds its
world only while it is queued, asleep or running, which is never past the point teardown already
waits for, an empty thread pool. If the policy ever returns nobody while every thread is a
candidate, the kernel takes the first candidate. The idle thread sits outside the policy, runs only
when nothing else can and halts. Every processor that schedules has one, so a thread that blocks or
exits always has a thread to switch to. It takes no thread lock, since one it held could wait
forever, so it wakes the service worker to log what calls and switches left behind. The other kernel
threads include the keyboard poller, file worker and reaper. A ring 0 frame is preempted at trap exit,
after end-of-interrupt, and only when it had interrupts enabled. Every spin lock clears that flag,
so critical sections need no preempt count. A ring 3 thread is preempted in its handoff, as a
thread. Every lock is dropped before a switch. A new or woken thread goes to its last processor if
that one idles, else to an idle one, else to its last, and any other processor it lands on gets the
reschedule vector. An idle processor tries the busiest queue first, then the next if all
candidates are pinned or still running. A move keeps interrupts off and holds at most one
queue lock. Along with thread lag, the last runnable member takes any service above the
local floor from each inactive level of its payer's path. An active branch keeps its own
position. The destination adds these differences to its floor-clamped keys. Unopposed
work advances the floor by at most the turn cost. No move changes completed service totals.
This bounds the work of a transfer by tree depth. Two CPUs that both have members of a
branch still make independent decisions.

A `WaitQueue` (`kernel/src/wait.rs`) is a list of threads linked through their records under the
queue's own lock, so a wake from a handler allocates nothing. A waiter checks its condition, links
itself and moves its wake word from running to parking under that lock, then blocks under its run
queue's lock only if no waker claimed the wait in between. A waker unlinks the thread and claims the
wait sequence it registered with, so a stale link never ends a later wait; a thread it claims after
the block waits until `on_cpu` is clear and is placed on its last processor's queue. A wait may also
end at a deadline, through its processor's list of sleepers. A decision places at most 16 due
sleepers and arms its alarm at once for the rest, and a world's teardown claims its waiting threads
16 at a time with interrupts on between batches.

Starting, waking and migrating threads join the tail in constant time. A thread returning from
the processor moves toward the head past threads with strictly later virtual deadlines. The
crossed threads keep their order. Equal deadlines retain arrival order. The ready list counts
adjacent pairs in reverse deadline order. When the count is zero the search stops at the first
eligible thread. Otherwise the pick considers the whole queue. A preempted thread competes last
in either case. Both the search for eligibility and the return to the queue can still walk its
full length.

Sleepers link both ways, so removal and insertion at either end take constant time. An interior
insert searches from the tail and equal deadlines wake in arrival order. A waiter unlinks
directly from its wait list. A broadcast visits the whole list under its lock. A ring wake from
outside its process takes only the oldest linked waiter.

An exiting thread marks its word dead and joins the
reaper's list, linked through its record; the reaper frees the record and unmaps the stack only once
the word is dead and `on_cpu` clear, after its process's teardown, and returns the frames when the
stack's shootdown completes.

`wost/src/sync.rs` has two lock kinds, and every lock names its rank as its first type parameter: a
`libs/lock-order` level, declared once per crate, whose number orders it. `wost` declares only
`Leaf`, the highest rank; `kernel/src/rank.rs` declares the storage, IOMMU, console and serial
thread locks, then a world pin, the per-object lock (a handle table, a memory object's frames, a
world's life), the kernel address space, the reaper's list or a world's thread list, wait lists and
run queues, as one chain whose ranks a constant assertion keeps ascending. `SpinLock` clears the
interrupt flag while held and restores the flag it found; setting the flag or switching threads
while one is held panics. `SpinLock::lock` borrows a `Held<M>` token mutably for the guard's life
and compiles only when the lock's level is declared after `M`. The thread's own token is
`ThreadContext`, which is `Held<Unlocked>`, so no blocking call compiles under the guard.
`lock_leaf` takes no token and is for take, mutate and return with no call-out. `lock_ranked` takes
the rank alone with no token, for the scheduler's locks that trap code takes and leaf locks nest
under. Each processor's entry page holds a word of the ranks it holds: a spin lock is taken only
when its rank is above every one held, and a leaf guard also holds `Leaf`, so nothing at all is
taken under it. A violation panics before the lock is waited on, and a user copy under a leaf guard
panics too. `ThreadLock` is for long work such as console output: it leaves interrupts on and
refuses trap context and any held `SpinLock`. Its holder can be preempted, so thread-lock ranks are
kept in a word in the thread's task record, or in the processor's block on a processor that runs no
thread, and they rank below every spin lock. `ThreadContext` is a zero-sized, non-`Send`, non-`Sync`
token, and every call that may block takes one. `wost` mints it in two places only: `boot::enter`,
which hands it to the kernel's entry function, and `task::thread_start`, which begins every thread
on its own stack and passes `&mut ThreadContext` and one `usize` argument to the thread's entry. The
boot thread's move to its guarded stack consumes its token and restarts through `thread_start`, so
trap code can reach no token. `thread::spawn` takes the entry and its argument.

There is no unwinding: every profile uses `panic = "abort"`. `wost::panic::terminate` disables
interrupts for good and refuses re-entry. It sends an NMI to every other online processor by APIC
ID, and each sets its stopped flag and halts for good. Only when every one has answered within a
bounded poll does `terminate` force-release every `wost` lock through each module's `force_unlock`
and clear the held-rank words; otherwise no lock is forced. Then it calls the kernel reporter. The
reporter (`kernel/src/panic.rs`) uses `try_lock` only, writes a framed record (`libs/panic-record`)
to serial and a panic screen to the console, and halts the machine.

After the serial record and before its closing line, the reporter stores the panic in the crash log
(`kernel/src/crash.rs`), so a second fault while storing still leaves the panic on serial and the
closing line means that the store has ended. It takes the region with one atomic swap, so it waits
for nothing, allocates nothing, maps nothing and touches no device. The stored form
(`panic_record::store`) is a SHA-256 digest, a magic, a version, a length, a sequence number and the
thread and message on one line of printable ASCII, cut at the end of its half of the region. The
digest covers everything after it, so a store that a second fault or a reset cut short reads as no
record.

The region has two halves, each with a record of this form. The panic takes the first. Once it is
complete and written back, the reporter stores the newest 8 trace records of each processor in the
second, under the same sequence number, in the text form of `trace_ring::Record`. It loads the rings
of the stopped processors and takes no lock. A fault there loses the trace and the closing line,
never the panic. A processor stopped inside a record left that record unpublished.

`commit` writes every line of the region back with `CLFLUSH` and a fence, because an INIT keeps the
caches but a platform reset discards them. The record survives a reset that keeps memory powered and
firmware that leaves the region alone, and nothing more.

The next boot treats the region as hostile bytes. Anything but a complete record is no record. A
good one is written as a `recovered-panic` boot record and a `crash-log:` line, with a further line
for each trace record stored beside it, and copied for ring 3 (section 7). The region is then
cleared, and only then can this boot's panics be stored. A panic before that point leaves the
earlier record for the next boot. One after it replaces the earlier record, which by then is only in
the serial log. So the recovered panic is the latest one stored, which need not be the last boot's.
The sequence number grows by one for each stored panic and starts again at 1 after a boot that
stored none.

The TSC is the clock and the local APIC timer is a one-shot alarm (`kernel/src/time.rs`). The alarm
is armed only for the next slice end, sleeper deadline or world clock refresh, so an idle kernel
with nothing due takes no timer interrupts. Time is nanoseconds through one multiply and shift
(`libs/timebase`). Start-up calibration measures both rates over 20–30 ms windows. An 8254 PIT
read-back captures each count with its status in mode 0. A count must be loaded and remain
monotonic before terminal output, which stays high through a numerical wrap. Two consecutive
measurements must agree to one part in 64. A complete CPUID leaf 0x15 rate on an invariant TSC
must agree with the measured rate too. Leaf 0x16 is diagnostic. Calibration gives up after five
measurements or five discarded windows. The PIT stays active as a watchdog and checks status
at both ends of a window. A terminal or invalid count makes the measurement inconclusive.
A reversed TSC at a genuine expiry remains a disagreement. Any pending vector with time left
on the current APIC countdown leaves its sample alone. Two consecutive conclusive disagreements
revoke public time. `Uptime` stays at the last trusted value and scheduling continues on a
private epoch.

The processor that calibrated owns the clock: only its expiries arm and judge the PIT watchdog,
and another processor's alarm programs only its own APIC timer. The origin is stored before the
conversion, which is published with Release and read with Acquire, so a reader on any processor
that sees a rate sees the origin taken with it. All processors publish the greatest reading in one atomic word. An older sample
cannot roll back time or overwrite revocation. A counter below the origin or a watchdog
failure freezes that same word. Each genuine expiry advances the private scheduler using
the measured interval or the start-to-terminal lower bound, with a one-tick floor.
A processor joins only if its `IA32_TSC_ADJUST` equals the owner's and a step test
run on both at once, each reading the counter under one lock, never sees it go back
(`time::counter_matches_owner`, `time::counter_steps_forward`). An NVMe or VT-d wait is
bounded by the clock, through `timebase::PollLimit` for NVMe, with a spin count only when no clock
exists.

The kernel's random generator (`kernel/src/random.rs`) is a `libs/entropy` `Base` and one `Local`
behind a leaf lock: a BLAKE2s pool and ChaCha20 keys with fast key erasure. `random::seed` credits
64-bit `RDSEED` words, or `RDRAND` words on a processor without `RDSEED`, through `cpu::SeedReader`,
which exists only where CPUID enumerates its instruction and retries a clear carry a bounded number
of times. A word of zero, all ones or one equal to a word credited since the last reseed is
discarded uncredited, so a source stuck in a cycle of up to four words cannot seed the generator.
The generator is ready after 256 credited bits, and the boot log names the source that seeded it.
`random::fill`
refuses with `NotReady` before then, and every draw replaces the key that produced it before it
returns. The kernel's `Local` draws each world key, so no world exists before the generator is
seeded and none derives its key from its parent. Each world also holds its own `Local`, its stream,
behind a lock of rank `Object`: `random::fill_stream` keys it from `Base` on its first draw and
again after every reseed, with the same erasure. The ring's `Random` draws from the caller's world
stream in 256-byte rounds. The stream is never derived from the world key, so the stored key reveals
no output.

A reseed hashes the old key with the pool's digest into the new key, and the pool restarts empty,
so the state holds no input to an earlier key. It happens once the pool holds 256 bits credited
since the last reseed and 60 s have passed on the caller's clock. The keyboard poller calls
`random::reseed_when_due` every 10 ms, which reads seed words only when the interval has passed
and stops at the first failed read, keeping the current key. The generator is built in place under
its lock, and every key, digest, keystream block and world key is cleared by `wost::mm::wipe`, a
volatile store the optimiser cannot drop, when it goes out of use. `libs/entropy` receives the wipe
as a function from the kernel, because it may not write `unsafe`.

## 6. The native ABI

A program's external authority is its handle table. The data path is a submission and completion
ring, with four synchronous calls beside it. The constants in this section are the ABI, and
`libs/native-abi` defines each of them once for the kernel and for programs.

### Handles and rights

A handle is a 64-bit value (`libs/handle-space`; the rights are `native_abi::Rights`). Bits 0 and
1 are always set, so zero is never a handle. Bits 2 to 19 are the slot index and bits 20 to 63 a
44-bit generation. A slot whose generation would reach 2^44 retires instead of repeating one. The
value is XORed with the table's mixer: the first 8 bytes of `entropy::derive(world key, "handle",
process ordinal)` with bits 0 and 1 cleared, derived once when the table is made and stored in it.
A handle resolves only in the table that issued it, because each table has its own entries.

The universal rights are `DUPLICATE` (bit 0), `TRANSFER` (1), `WAIT` (2) and `INSPECT` (3). The
per-type rights are `READ` (8), `WRITE` (9), `EXECUTE` (10), `MAP` (11), `TRAVERSE` (12),
`ENUMERATE` (13) and `MODIFY` (14). An undefined bit is refused, never masked. The object types are
an `Endpoint`, a `File`, a `Directory`, a memory object, a world, a reply right, a staged space, a
process observation, a code quota, the console, its input, the image store, a stored image, a
snapshot, a guest, a network queue, a process event, an extension, the log of a recorded world and
the trace
(`kernel/src/object.rs`).

Each process's table is an object in its world's table pool (`kernel/src/handle.rs`). Its capacity
is the world's handles limit (64 for the root world), and its entry pages, 32 entries each, are
arena frames taken when it is made, so a ring operation never allocates for a handle. The entries
sit behind one object lock (`rank::Object`, taken with a thread context). Held and promised counts
share one atomic word; a retired slot stays counted, so the quota never promises a slot that no
longer exists. An entry names its object by `ObjectRef`: a `Local` endpoint or memory object in
the same world, a shareable memory object of another world by its world and place, a world by its
node, a reply right by its caller, a network queue by its card, shard and loan generation, a process
event by its process, or a `File` or `Directory` value. The foreign memory object, the world, the
network queue and the event are weak names. A local object is counted:
a handle holds one strong reference, a `Duplicate` takes another, and `Close` or the table's teardown
releases it, so the object goes with its last reference. An entry is free, live, retired, or moving
while a channel write holds it (`libs/handle-space`): a moving entry resolves for nothing, and the
write either restores it with its value and rights or erases it.

A new program's table holds exactly one entry at birth, an endpoint with `TRANSFER READ WRITE`:
either one whose peer is closed, or one end of a channel the kernel's spawn was given. Every later
handle arrives through a ring operation that a held handle authorizes or a channel read, and `Close`
ends one.

### Channels

`ChannelCreate` makes two endpoints in the caller's world, each naming the other, and returns a
handle to each with `TRANSFER READ WRITE` (`kernel/src/channel.rs`, `kernel/src/queue/channel.rs`).
An endpoint handle never carries `DUPLICATE`, so `Duplicate` of one answers `DENIED`: an endpoint is
named by one handle or one inbox entry at a time, and every move carries its only reference. An
endpoint is an object in its world's endpoint pool with its inbox: 16 message descriptors and 8
armed readers in the record, and one arena data frame of its own holding the 2304-byte byte ring, 32
moved-handle slots, each an object reference with its rights and the world whose count it holds as
40 plain bytes, and the caller of each descriptor that holds a call (`libs/channel-state`). Its
holder's world pays for all of it when the endpoint is made, so a write allocates nothing. An
endpoint names its peer by world and place, and the peer may live in another world: a write reaches
it under a pin of that world for one step.

`ChannelWrite` reads a message descriptor from the registered buffer its submission names, at an
8-byte aligned offset (`native_abi::message`: at most 2048 bytes and 16 handles,
`native_abi::limits`). It takes every named handle out of the writer's table in one step under the
table lock, each needing `TRANSFER` and keeping the rights the descriptor names within those it
holds, then commits the message into the peer's inbox under the peer's lock. A full inbox answers
`FULL`, a closed peer `PEER_CLOSED`, a peer that kept moving between worlds through the write
`BUSY`, and moving the receiving endpoint into its own inbox `DENIED`, as does moving a sealable
memory object, a guest, an extension, the trace, or another world's object, into another world, a
world handle into a world that is neither it nor an ancestor, or a handle that the rights policy of
either world refuses; each restores every taken handle with its value and rights. A writing endpoint
that left its table in a message meanwhile answers `BAD_HANDLE`. A committed message's handles are
erased from the writer's table, and each object's strong reference moves with it, held by the inbox
until a reader installs it. The writer reaches the peer only under a strong reference of its own, so
the peer cannot go mid-write.

`ChannelRead` reads the head message into the descriptor at its buffer offset when it fits the
declared room, reserving a table slot for each moved handle first; a message too large answers
`TOO_SMALL` with its size and stays queued. An empty inbox with an open peer arms the read: a
pending entry in the reader's queue and a place in the endpoint's 8 armed readers. A write pops the
oldest armed reader and marks its entry ready, and the reader's next `RingWait` performs the read in
its own context. A woken read that ends without taking the head message, whatever it answers, or one
cancelled after its wake, wakes the next armed reader, so no read waits while a message is queued.
Once the inbox is empty and the peer is gone, a read answers `PEER_CLOSED`.

A moved object stays in its sender's world while in transit. A read that takes an endpoint of
another world re-homes it: the reader's world first earmarks, for each such endpoint, a data frame
and a record page with its directory path, and a refusal answers `NO_MEMORY` with the message still
queued. The head message cannot be skipped, so a reader that cannot afford its endpoints raises its
reservation or closes the channel. Under one pin of the old record's world, and only while that
world is live, the kernel freezes the old record, copies its inbox and frame into a new endpoint in
the reader's world, and forwards the old record to the new one. A write that meets a frozen record
waits the freeze out holding nothing and then follows the forward, and a peer's close during the
freeze is passed to the new endpoint. The kernel then points the peer's current record at the new
endpoint and the new endpoint at it, waiting out a peer frozen by its own re-home, and in the same
step, under the pin of the peer's world, reads the peer's record back so a close in between is not
lost. It then points any record of the other side still naming the old record at the new one, and
releases the old record, whose frame returns to the sender's world. A forward is followed even in a
dying world; a peer that closed, or that was never forwarded and is gone or in a dying world, leaves
the new endpoint `PEER_CLOSED`. A forwarded record outlives every link that names it: the re-home
moves those names before its release, the only point where a live world's forwarded record can lose
its last reference, and before a dying world closes to pins, its teardown moves them for each of its
forwarded records. Each move sets a record only if it still names the old one, follows at most one
forward and starts again at most once, so a teardown's walk is bounded whatever other worlds do:
past that point the other side's re-home has finished and moved the name itself. Since the moved
reference was the endpoint's only one, no handle names the old record afterwards: only a peer's
write that raced the repoint meets the forwarded record. A write follows every forward it meets, and
when the record it reaches is gone, or names another record of the writer's side, it starts again
from its own link, which each re-home of the peer moves before releasing the old record. A gone
record that the writer's link still names means the peer closed. A write moves on through at most
four records this way and then answers `BUSY`, so its cost is fixed however often another world
moves the peer; it waits only on a freeze, which each record has at most once. An object whose world
is no longer live installs as a dead entry: every use answers `DEAD` and `Close` frees it. Each
handle a re-homed inbox carries meets the rule of a direct write into the reader's world; one that
may not enter, such as a sealable memory object, arrives dead, and its reference stays in the old
record until that record's own world destroys it. A shareable memory object read into another world
arrives as a weak name: the read releases the sender's count under a pin of the sender's world, and
the name arrives dead when that count was the last or the world is no longer live.

An endpoint goes with its last strong reference. Its inbox's messages are destroyed with every
handle they carry, each other world's count released under a pin of that world, its peer turns
`PeerClosed` (following one re-home of the peer, since the repoint of any later one finds the
endpoint closed or gone), and both endpoints' armed readers are woken. An
endpoint that loses its last reference inside another's destruction joins a chain instead of
recursing, so nesting depth costs no stack. Only the endpoint's own world destroys it: a last
reference released under a pin puts it on its world's condemned chain, which the reaper destroys,
so no pinned step takes a second pin. A world's endpoints, those left only in each other's inboxes
included, are destroyed when its teardown detaches it, after no other world can pin it; each closes
toward its peer, and what it still had in transit in another world's inbox arrives dead there,
since that inbox holds only bytes.

`ChannelCall` (opcode 27) sends the message at its descriptor like a write, and the reply lands in
the same descriptor (`kernel/src/queue/call.rs`). Each of the queue's 8 pending slots has a call
cell (`libs/channel-state`: state and generation in one word) and a staging record. At admission the
caller's world prepays everything a reply can need: a table slot per declared reply handle, a
staging frame for the reply's handles, and the frames to re-home each of them. The call's entry
joins the endpoint's inbox in the one order with messages, and its cell turns `Queued` under the
inbox lock, so no reader finds an entry whose call is not yet queued. `argument` is a deadline in
world nanoseconds, rounded up to the precision, `u64::MAX` for none; the ring's expiry ends a call
still `Queued` or `Delivered` with `TIMED_OUT` (21).

A `ChannelRead` that takes a call moves its cell to `Delivered` and installs a reply right
(`TRANSFER WRITE`, never `DUPLICATE`) in a slot reserved with the message's, returning it in the
descriptor's reply field. A call whose cell had already ended is discarded with every handle it
carried, and the read takes the next entry. The right names the caller's queue, slot and cell
generation, so a right for an earlier call meets a newer generation and fails. `Reply` (opcode 28)
resolves the right, takes the reply's handles, then under at most one pin of the caller's world
claims the cell, copies the bytes into the buffer the caller named, stages the handles and
completes the cell, all in one call. It answers `OK`, or `PEER_CLOSED` when the call already ended, and the right
is spent either way; a reply larger than the caller's room answers `TOO_SMALL` with that room and
keeps the right. A spent right answers `BAD_HANDLE`.

Every other outcome is one cell transition under at most one pin: dropping a reply right, by
`Close` or by its table's teardown, makes a delivered call `ABANDONED` (20), and destroying an
endpoint makes each call still queued in it `PEER_CLOSED`. Each of these wakes the caller, whose
next ring wait takes the outcome in its own context, installing the staged handles (re-homing
endpoints from its prepaid frames) and posting the completion with the reply's bytes and handles.
`Cancel`, the caller's own deadline and the caller's teardown end a queued or delivered call at
once, writing flag `DELIVERED` into the descriptor when the server had received it. A caller's
teardown waits while a reply is being copied in, and then returns the staged handles to their
worlds.

### The ring

Each program has one ring, version 8, and buffer 0. Each maps one page at the address
in the entry block (`kernel/src/queue.rs`, layout in
`native_abi::ring`). The queue is an object in its world's queue pool, and both pages are arena
data frames of that world, mapped without ownership and kept alive by the mapping. The kernel
reads ring memory once into a snapshot and acts only on copies.

| Offset | Contents |
|---|---|
| 0 | header: version (0), submission count (4), completion count (8), submission head (16, kernel writes), submission tail (20, user writes), completion head (24, user writes), completion tail (28, kernel writes), handle translation (`u64` at 32, initially zero) |
| 64 | 8 submissions of 64 bytes |
| 576 | 16 completions of 32 bytes |

A submission is opcode (`u32` at 0), token (`u32` at 4), handle (`u64` at 8), second (`u64` at
16), offset (`u64` at 24), argument (`u64` at 32), length (`u32` at 40), buffer (`u32` at 44), at
(`u64` at 48) and flags (`u64` at 56). A completion is token (`u32` at 0), status (`u32` at 4),
value (`u64` at 8), extra (`u64` at 16) and a reserved zero `u64`. A byte range names a registered
buffer by index and a byte offset in it. Buffer 0 is the data page; `BufferRegister` makes a
shareable memory object of the caller's world buffer 1 to 15. The queue holds each registration
with a strong reference and a writer until the process ends, and an index already registered
answers `BUSY`, so a buffer a call was admitted against is still there, at the same size, when its
reply is copied in under a pin of the caller's world. The channel opcodes and replies read and
write descriptors through any registered buffer; `OpenAt`, `Read`, `Random` and `WorldCreate`
use buffer 0 alone. An
opcode reads only its own fields: a nonzero field it does not use, or a flag bit it does not
define, is refused with `DENIED`. Each direction has one producer and one consumer: the
producer writes the entry and then release-stores the index, and the consumer acquire-loads the
index and copies the entry once. `wost` accesses each publication word with one aligned 32-bit
`mov`, because ring 3's plain stores make a Rust atomic over them unsound.

Every operation posts exactly one terminal completion. Completion space is reserved when a
submission is accepted, so the completion ring cannot overflow, and an operation that produces a
handle reserves its table slot then too. Every submission field is a value ring 3 chose, so the
kernel narrows it with `try_from` and refuses or saturates.

A thread in `RingWait` samples the ring's `readied` count, scans the pending entries for one that is
due, and sleeps until the earliest deadline it saw unless the count has moved. An operation left
pending by `RingEnter` advances that count and wakes the ring after its entry is in place. So a
thread already asleep scans again with the new entry, whether that entry was ready when it was
inserted or has an earlier deadline than the ones before it. A process end, a kill and a file open
post from another thread, so the caller names the completion tail it last read: one posted between
that read and the call ends the wait at once.

| Opcode | Name | Effect |
|---:|---|---|
| 1 | `Echo` | completes with the argument |
| 2 | `Uptime` | completes with world time in nanoseconds, the value the time page shows |
| 3 | `Duplicate` | needs `DUPLICATE`; completes with a new handle whose rights may only narrow. A rights policy that refuses this or any later derivation makes the operation answer `DENIED` |
| 4 | `Timer` | completes once world time reaches `argument` nanoseconds past now, rounded up to the precision; the value is that deadline |
| 5 | `Cancel` | ends the oldest operation whose token is `argument`; the target still completes once, with `CANCELLED` |
| 6 | `OpenAt` | resolves the path in `buffer`, `at`, `length` from a directory handle; completes with a new handle. A path naming the directory itself is `BAD_PATH` |
| 7 | `Read` | reads file `handle` from file offset `offset` into `buffer` at `at`, up to `length` bytes |
| 8 | `Random` | fills `length` bytes of `buffer` from `at` with output of the caller's world stream; completes with the byte count, or `UNAVAILABLE` before the generator is seeded |
| 9 | `Close` | ends `handle`; its object goes once no handle or kernel reference holds it |
| 10 | `BufferRegister` | makes the shareable memory object `handle` (`READ WRITE`) buffer `argument`, 1 to 15 (`BAD_BUFFER` otherwise); a sealable object answers `DENIED`, a registered index `BUSY` |
| 11 | `MemoryCreate` | makes an object of `argument` zeroed pages in the caller's world. Flag bit 0 makes it shareable. Flag bit 1 lets the root create a shareable VirtIO block loan with ten pages per queue, and completes with `extra = 1` for a writable device. Bits 2, 3 and 4 select root-created VirtIO network (36 pages per pair), 82574L (66 pages) and NVMe (32 pages) loans respectively. The field `second` gives a shareable object that many mapper slots, at most 64 (`limits::MAPPERS`, `LIMIT` past it, `DENIED` on a sealable object), paid for by the caller. The handle carries `TRANSFER READ WRITE MAP`, plus `DUPLICATE` for shareable objects |
| 12 | `MemoryCopy` | copies `length` bytes from object `second` at byte `argument` into object `handle` at byte `offset`, including overlapping ranges of one object as if through a temporary buffer; needs `READ` and `WRITE`, and both ranges inside their objects (`BAD_BUFFER` otherwise) |
| 13 | `MemorySeal` | with flag bit 0, seals the sealable object `handle` read-only, or with bit 1 for execution against the caller's own code quota, which `second` names (`MODIFY`, `NO_QUOTA` past it); needs `WRITE` and no writer (`BUSY`), and a writable mapping is a writer. Completes with the new handle `DUPLICATE TRANSFER READ MAP`; the old value is gone |
| 14 | `SpaceCreate` | makes an empty staged space in the caller's world; completes with a handle `TRANSFER MAP` that `Reserve`, `Map`, `Unmap` and `ProcessSpawn` name. `NO_MEMORY` when the arena cannot cover its tables |
| 15 | `Reserve` | records `argument` pages in space `handle` (0 for the caller's, `MAP`). A zero `offset` chooses a seeded range aligned to 2 to the power of `flags` pages (at most 9). A nonzero `offset` supplies a page-aligned address and requires zero `flags`. Returns the address or `NO_ADDRESS` |
| 16 | `Map` | maps `length` pages of object `second` from byte `offset` (page aligned) at address `argument` in space `handle` (0 for the caller's, else a staged space with `MAP`); flag bit 0 `WRITE` takes a writer, bit 1 `EXECUTE` needs a sealed executable object, its `EXECUTE` right and lands inside a `Reserved` record, which it carves. Flag bit 2 `PRIVATE_WRITE` stages one page from a local sealed read-only initializer at offset 0 for a descendant spawn. Needs `MAP` and `READ`; rights are checked before state and address. Completes with the address, or `NO_ADDRESS` when the range is taken or not user memory, `LIMIT` past 64 records. An object of another world maps through one of its mapper slots: `LIMIT` when none is free, `DEAD` when the object or its world is ending |
| 17 | `Unmap` | removes the whole mapping record at `argument` of `length` pages (`NOT_FOUND` otherwise) and completes after the flush that cleared its translations; only then does a writable record's writer go |
| 18 | `WorldCreate` | makes a child of the caller's world from the 48-byte world descriptor in buffer 0 at `at` (8-byte aligned): version 3, frames per colour, colour mask (0 for the parent's), descendants, threads and handles per table, flags (bit 0 grants the raw time right), precision in nanoseconds (`u64` at 32, 0 for the parent's), code pages (at 40) and a zero word. Code pages come from the caller's own code quota, which `second` names (`MODIFY`); both are zero or neither is. Completes with a world handle `DUPLICATE TRANSFER INSPECT SPAWN KILL FREEZE` and, for code pages, a handle to the child's quota `TRANSFER MODIFY` as `extra`; `NO_QUOTA` when the caller's quota cannot cover the pages, `NO_MEMORY` when the parent cannot donate the frames, `LIMIT` past a budget, the depth, the parent's mask, or a precision finer than the parent's or not the root's times a power of two, `DENIED` for an unknown flag, another world's quota or a raw grant from a world without the right, `DEAD` when an ancestor is dying |
| 19 | `WorldKill` | needs `KILL`; completes once the world is gone and its frames are its heir's, after its descendants detach; `DEAD` for a world already dying, `DENIED` for the root, `NO_ROOM` past 8 waiting kills of one world. A cancel ends the wait, not the kill |
| 20 | `WorldInspect` | `handle` names a world (`INSPECT`) or is 0 for the caller's; completes with reserved and used frames. With `WORLD_SERVICE` (bit 0), the root alone can read subtree CPU nanoseconds rounded down to its clock precision and `extra` holds submitted NVMe reads from file service and driver batches in 512-byte units |
| 21 | `ProcessSpawn` | spawns a process from the 64-byte spawn descriptor in buffer `buffer` at `at` (8-byte aligned, `native_abi::spawn`) into the caller's world or a descendant (`SPAWN`); consumes the staged space and moves the bootstrap endpoint (both `TRANSFER`). Completes with a process handle `DUPLICATE TRANSFER WAIT INSPECT`; `DENIED` for a bad start or stack, `NO_QUOTA`, `NO_MEMORY`, `LIMIT`, `DEAD` |
| 22 | `Wait` | needs `WAIT` on a process handle; completes when the process has ended with the detail as value and the kind (1 exited, 2 faulted, 3 killed) as `extra`; `LIMIT` past 4 pending waits |
| 23 | `ThreadCreate` | starts a thread of the calling process at `argument` with its stack top in `offset` and `second` in `rdi`, and no entry block. The entry must lie in an executable record of a sealed executable object and the top, 16-byte aligned, just above a writable object record, in the caller's space (`DENIED` otherwise); `LIMIT` past the world's threads limit, `BUSY` while another thread's operation has the space, `DEAD` once the process is ending. For a bound driver the flag `NETWORK_SHARD` (1) or `E1000E_SHARD` (4) places the thread on the processor of the network queue `handle`, which needs `READ`, and `NVME_SHARD` (2) on the one for generation `handle` and shard `length` |
| 29 | `ReadDirectory` | needs `ENUMERATE` on a directory handle. Reads one page into a 512-byte region of buffer 0 and returns the number of bytes produced. With flag bit 0, resumes from the cookie at the start of that region |
| 30 | `WriteConsole` | needs `WRITE` on a framebuffer console handle. Copies up to 256 bytes of UTF-8 from buffer 0 at `at` and completes with the byte count once rendered |
| 31 | `ReadInput` | needs a keyboard handle with `READ` and without `TRANSFER`. Completes with one Unicode scalar from a translated keypress. Waits on an empty text queue and accepts cancellation |
| 32 | `VirtioBlockAttach` | the root lends memory `second` to the driver world `handle` and receives the generation and queue count |
| 33 | `VirtioBlockQueue` | obtains a DMA address pair at `offset` on shard `length` under generation `argument` |
| 34 | `VirtioBlockNotify` | rings the bound shard and returns the prior interrupt sequence |
| 35 | `VirtioBlockInterrupt` | waits for a new interrupt sequence on the bound shard |
| 36 | `VirtioNetworkAttach` | like block attach, for receive/transmit pairs |
| 37 | `VirtioNetworkQueue` | obtains the DMA address pair at `offset` of the VirtIO network queue `handle`, which needs `READ`, and binds its loan to the calling process. Answers `DEAD` once the loan has ended |
| 40 | `NvmeAttach` | the root lends `second` to `handle` on queue `length` for native blocks `[argument, offset)` and receives the generation and native block size |
| 45 | `E1000eAttach` | the root lends `second` to `handle` with completion processor index `length` and receives the generation |
| 46 | `E1000eQueue` | as `VirtioNetworkQueue`, for an 82574L queue |
| 47 | `ImageOpen` | requires `READ` on the store, takes exactly 32 SHA-256 bytes and returns a `READ DUPLICATE TRANSFER` image handle or `NOT_FOUND` |
| 48 | `ImageRead` | requires `READ` on an image and reads up to 512 bytes at `offset` into the selected buffer, returning the byte count or zero at EOF |
| 49 | `WorldFreeze` | root holder of `FREEZE` closes a live leaf to spawns once all its threads park. Returns the count or `BUSY` |
| 50 | `WorldResume` | root holder of `FREEZE` opens a frozen leaf and releases the parked threads. Returns the count or `BUSY` |
| 51 | `WorldSnapshot` | root captures a frozen direct child with `FREEZE SPAWN INSPECT`. Returns a `SPAWN INSPECT` snapshot handle and process count. Answers `DENIED` for a world with a rights policy |
| 52 | `WorldClone` | root instantiates a snapshot with `SPAWN`. Returns a new world handle and the identity seen at the continuation. A nonzero `second` moves the caller's endpoint into the first process's reconnect slot. It needs `TRANSFER` and every right the slot kept, or answers `DENIED`, as does a snapshot without the slot |
| 53 | `WorldProcess` | root acquires a process observation by zero-based index in a clone with `INSPECT` |
| 54 | `WorldSave` | root publishes the resident snapshot on the exclusive world volume and receives a receipt handle and byte count. A snapshot with a guest answers `DENIED`. Without the volume it returns `UNAVAILABLE`, and `IO` once the volume's controller has stopped |
| 55 | `WorldLoad` | root restores a receipt with `SPAWN` into a fresh child. Returns the world handle and continuation identity, or `IO` once the volume's controller has stopped |
| 56 | `WorldDiff` | root compares a page at aligned virtual address `offset` in process ordinal `argument` with `INSPECT` on both resident snapshots (`handle`, `second`). Returns the differing byte count and first differing offset, or 0 and 4096 for equality |
| 57 | `GuestCreate` | makes the caller's world's one guest with `argument` bytes of RAM, whole pages up to 64 GiB. Returns a `READ WRITE EXECUTE` handle. Answers `LIMIT` past that size or for a second guest and `UNAVAILABLE` where the processor cannot run one |
| 58 | `DeviceGrant` | the root gives the spare PCI device to the child world `handle`, which needs `KILL`. Returns the generation, and the vendor and device numbers in `extra`. Answers `BUSY` while another world has it and `UNAVAILABLE` without one |
| 59 | `DeviceMessage` | completes once the device granted under generation `argument` has sent a message that no run of its guest has taken. Answers `DENIED` outside the grant |
| 60 | `NetworkQueueOpen` | the root opens pair `length` of the loan its child world `handle`, which needs `KILL`, has under generation `argument`. Flag `NETWORK_SHARD` (1) names the VirtIO card and `E1000E_SHARD` (4) the 82574L, exactly one. Completes with a network queue handle `TRANSFER READ WRITE`. Answers `DEAD` for a generation that is not live, `DENIED` for a world without that loan, `BAD_HANDLE` past its pairs and `BUSY` once the pair was opened |
| 61 | `NetworkInterrupt` | completes with the interrupt sequence of the network queue `handle`, of either card, once it differs from `second`, at once when it already does. Needs `READ` and the bound process. It has no deadline and accepts cancellation. Answers `DEAD` once the loan has ended and `NO_ROOM` without a free pending slot |
| 62 | `EventOpen` | completes with a handle `DUPLICATE TRANSFER WRITE` to the calling process's own event |
| 63 | `EventRead` | completes with the calling process's event count once it differs from `argument`, at once when it already does. It has no deadline and accepts cancellation. Answers `LIMIT` at the last count and `NO_ROOM` without a free pending slot |
| 64 | `ExtensionLoad` | checks and emits the rights program of `length` bytes at `at` in buffer 0, and charges its pages to the caller's own code quota `handle` (`MODIFY WRITE`). Completes with an extension handle `TRANSFER WRITE`. Answers `DENIED` for a program the checker refuses, `NO_QUOTA`, `LIMIT` past 8 live extensions of the world, `BUSY` while another load of the world runs, and `UNAVAILABLE` before the random generator is seeded |
| 65 | `ExtensionAttach` | makes the extension `second` (`WRITE`) of the caller's world the rights policy of the world `handle` (`KILL`), a descendant of the caller's that never had a process. Completes with 0. Answers `DENIED` for any other world, one that has a policy or one that began a spawn, `DEAD` for a world that is gone or dying and `BUSY` while another operation holds the world's record |
| 66 | `LogTakeOver` | makes what the replay log `handle` (`WRITE`) was handed all that it will be, after which its world goes on live and writes the same log. The endpoint `second` leaves the caller's table and gives the world's outside endpoint its peer; it is zero for a world recorded without one. Completes with the position where the world's own records start. Answers `DENIED` for the log of a recording and where the endpoint is missing, extra or short of rights, `BUSY` for a second takeover, while another prepares and, with an endpoint, while the world is frozen, `DEAD` once the log ended, was closed or stopped, and `NO_MEMORY` when the caller's own world has no frame to lend for the step. A refusal leaves the endpoint with the caller and the replay as it was. A world that ends while the operation runs can still give `OK`: the endpoint is then spent and its peer finds the channel closed |
| 67 | `WorldRecord` | as `WorldClone` for the snapshot `handle` and the endpoint `second`, with every input the new world gets through the kernel logged into the memory object `argument` (`READ WRITE`, sealable, at least `native_abi::replay::LOG_BYTES`). With flag bit 0 `REPLAY` it instead replays the log whose `Start` the object already holds at byte 0, and `second` is zero. Returns the world handle, and in `extra` the log's one handle, `WRITE` alone. Answers `DENIED` for a snapshot that a log cannot cover and for a `Start` of another snapshot or ABI, `TOO_SMALL` for less memory and `UNAVAILABLE` without a clock |
| 68 | `LogAdvance` | gives back the bytes of log `handle` (`WRITE`) before position `argument`, or in a replay hands over the bytes written before it, and completes with the kernel's position once it differs from `second`, at once when it already does. It has no deadline and accepts cancellation. Answers `DENIED` for a position the root cannot have reached, which after `LogTakeOver` is one past the kernel's, `DEAD` once the log has ended at `second`, with the last record's number in `value` and in `extra` why a replay stopped (`replay::check`, 0 for no fault), and `NO_ROOM` without a free pending slot |
| 69 | `WorldDigest` | root writes the SHA-256 of the resident snapshot `handle` (`INSPECT`) into `buffer` at `at` and receives 32. A `length` below 32, or a range outside the buffer, answers `BAD_BUFFER`, and a stored snapshot or one with a guest `DENIED` |
| 70 | `WorldMetrics` | writes the 80-byte record of `native_abi::metrics` for the world `handle` (`INSPECT`), or the caller's for 0, into `buffer` at `at`; completes with the record's size. A `length` below it, or a range outside the buffer, answers `BAD_BUFFER`, and a world that is not live `DEAD` |
| 71 | `TraceRead` | copies whole 32-byte records of processor `argument` from the trace `handle` (`READ`), from position `second` on, into `length` bytes of `buffer` at `at`. Completes with the next position, and in `extra` how many records before it were overwritten unread; the rest of the distance was copied. Answers `NOT_FOUND` for a processor number of 16 or more, `DENIED` for a position past the newest record and `BAD_BUFFER` for less room than one record |
| 72 | `WorldExport` | root writes the resident snapshot `handle` (`SPAWN INSPECT`) as one stream to the start of its own sealable memory object `argument` (`WRITE`), whole or, with a resident snapshot in `second` (`INSPECT`), as an increment over that base. Completes with the stream's length. Answers `TOO_SMALL` with the length in `extra` where the object is shorter, and `DENIED` for a stored snapshot or one with a guest. A refusal can leave part of a stream behind |
| 73 | `WorldImport` | root makes a snapshot, `SPAWN INSPECT`, from the first `offset` bytes of the memory object `argument` (`READ`). `second` is the base of an increment (`SPAWN INSPECT`), else 0, and `handle` the caller's own code quota (`MODIFY`). Completes with the snapshot's handle and in `extra` its process count. Answers `DENIED` where the stream names another base or none, `NO_QUOTA` where the quota does not cover its code, `UNAVAILABLE` where its processor differs in what the header says of it and `BAD_BUFFER` for a stream that is damaged or of other versions. A refusal keeps nothing |

The receipt pins the digest, stored length and expanded length. The archive binds the native entry and ring versions,
resource limits, clock policy and elapsed time to the saved process set. Each process carries its
continuation, event counter, handle slots, drained ring, memory records, bytes, working set and the
read-only objects its handles name, by mapping record where one has the same object.
Restore checks the entire stream before admitting a child. A sealed object at the same extent
as in the preceding process can refer to that backing after a full byte comparison at capture.
Other pages encode as zero, a literal or a reference to a byte-identical earlier literal in a
bounded dictionary. The manager can close the resident snapshot and retire its source before
loading a receipt. Only the `Worlds` NVMe lease admits this writer.

After page deduplication, a complete 3,968-byte chunk can omit zero 64-byte
lines. Its retained lines precede a little-endian trailer with the preceding
sparse chunk number (one-based, zero ends the chain), byte count (both u32)
and omission mask (u64, first line in bit 61). Dense chunks and the final
partial chunk stay verbatim. A shorter stream ends with `WZSPARS1`, expanded
length (u64) and last sparse chunk number (u32). Restore validates both digest
levels before expanding backward in the space the receipt reserved.

Verus checks both passes of `memory_object::sparse` over any store of bytes that keeps the `Store`
contract. Expanding a packed stream gives back the original bytes. Neither pass overwrites a byte
it has not read or writes past the expanded length, and a malformed stream is refused. The kernel's
arena pages meet that contract by review.

The statuses are `OK` (0), `UNKNOWN_OPCODE` (1), `NO_HANDLE_SLOT` (2), `BAD_HANDLE` (3), `DENIED`
(4), `CANCELLED` (5), `NOT_FOUND` (6, no matching operation, mapping or image), `NO_ROOM` (7),
`BAD_BUFFER` (8), `NO_ENTRY` (9), `BAD_PATH` (10), `UNAVAILABLE` (11), `IO` (12, a device or
volume failure), `NO_MEMORY` (13, the caller's arena cannot cover the operation), `BUSY` (14),
`NO_QUOTA` (15, a code quota cannot cover an execute seal, an extension or a child's code pages),
`NO_ADDRESS` (16), `DEAD` (17, the object or its world is gone or dying), `FULL` (18), `PEER_CLOSED`
(19), `ABANDONED` (20), `TIMED_OUT` (21), `TOO_SMALL` (22) and `LIMIT` (23, a world limit or a fixed
per-object limit). A pending operation stays in its slot until its completion is posted, and ring
pages are reclaimed only once the queue is quiet. Cancellation is advisory.

`OpenAt`, `Read`, `ReadDirectory` and `Random` move data through buffer 0, so the kernel validates
no user pointer for them. A file opened from a directory gets `READ` plus the directory's universal
rights. The boot loader passes the mounted FAT root to the supervisor with `ENUMERATE` alone.

Directory pages begin with a 32-byte cookie, a flags byte, an entry count and two reserved bytes.
Each entry contains its name length, a directory flag and the name bytes. End of directory sets
flag bit 0. Otherwise the caller copies the cookie into the next request. A successful page can
contain zero names and still advance, for example when a FAT sector contains only deleted entries.
The worker advances at most one FAT sector per request. A keyed tag binds the cookie to its
world and directory, so only an issued continuation can choose a later position. A fresh
request starts at the beginning. A cookie from another directory or world returns `BAD_BUFFER`.

### Calls

The `0x80` gate dispatches on `rax` (`kernel/src/user/call.rs`, numbers in `native_abi::Call`).

| `rax` | Call | Effect |
|---:|---|---|
| 0 | `Exit` | ends the process with the status in `rdi`; every other thread of the process retires on its way back to ring 3, and a waiting one is woken to do so. It does not return |
| 1 | `RingEnter` | reaps up to the completion head, expires due timers, serves submissions; returns how many completions it posted |
| 2 | `ThreadBase` | sets `FS_BASE` to `rdi`; `-EINVAL` outside user space |
| 3 | `RingWait` | returns at once when nothing is in flight or the completion tail is not `rdi`, the tail the caller last read, else sleeps until an operation is due and serves it; returns how many completions were posted meanwhile |
| 4 | `ThreadExit` | ends the calling thread. The last thread supplies the status in `rdi` unless exit, fault or kill ended the process first. It does not return |
| 5 | `Call` | calls endpoint `rdi` with the descriptor in buffer `rsi` at `rdx`, deadline `r10` in world nanoseconds (`u64::MAX` none); returns the status, the reply in the same descriptor |
| 6 | `Receive` | reads endpoint `rdi`'s head message into the descriptor in buffer `rsi` at `rdx`, waiting until deadline `r10`; returns the status, with the reply right of a call in the descriptor |
| 7 | `ReplyReceive` | replies through right `rdi` with the descriptor in buffer `rdx` at `r10`, then receives on endpoint `rsi` into it until deadline `r8`; a refused reply sets descriptor flag `REPLY_REFUSED` |
| 8 | `Uptime` | reads the caller's world clock in nanoseconds |
| 9 | `BlockNotify` | rings the bound VirtIO block shard in `rsi` under generation `rdi` and returns the 63-bit interrupt sequence before the notification |
| 10 | `BlockWait` | waits on the same generation and shard for a sequence other than `rdx` until the absolute world deadline in `r10` and returns the observed sequence |
| 11 | `NetworkNotify` | rings the VirtIO network queue `rdi`: its receive side for 0 in `rsi`, which needs `READ`, or its transmit side for 1, which needs `WRITE`. Returns the 63-bit interrupt sequence before the notification |
| 12 | `NetworkWait` | waits on the VirtIO network queue `rdi` (`READ`) for a sequence other than `rsi` until the absolute world deadline in `rdx` and returns the observed sequence |
| 13 | `NvmeReadBatch` | reads 32 native blocks under generation `rdi` on lane `rsi` from LBA `rdx` and returns the native block size |
| 16 | `E1000eNotify` | publishes receive and transmit tails in `rsi` and `rdx` for the 82574L queue `rdi`. All ones skips a tail. A receive tail needs `READ` and a transmit tail `WRITE` |
| 17 | `E1000eWait` | waits on the 82574L queue `rdi` (`READ`) after sequence `rsi` until deadline `rdx` |
| 18 | `E1000eExchange` | publishes both tails in `rsi` and `rdx` for the 82574L queue `rdi` (`READ WRITE`), waits for both last descriptors and returns the interrupt sequence. The relative timeout in `r10` must be positive and at most five seconds |
| 19 | `EventWait` | returns the process event count if different from `rdi`, otherwise waits until the absolute world deadline in `rsi`. Zero in `rdi` always observes without waiting |
| 20 | `EventSignal` | advances the count, wakes all process event waiters and pending `EventRead` operations and returns the new count. Exhaustion returns `LIMIT` without wrapping |
| 21 | `Checkpoint` | a non-root process parks its sole thread until resumed. Requires a drained ring and no registered buffers. Returns zero on resume, the new identity in a clone or a negative ring status. In a recorded world whose log then gets a later `Start`, every other register comes back as at the start of a thread |
| 22 | `GuestStart` | gives guest `rdi` (`EXECUTE`) its first state: RIP `rsi`, RSI `rdx`, CR3 `r10` and GDT base `r8`. Answers `BUSY` once started |
| 23 | `GuestRun` | runs guest `rdi` (`EXECUTE`) with the `Resume` word in `rsi` until it exits or the world clock reaches `rdx` (`u64::MAX` none), and returns the `Exit` word. Answers `DENIED` before a start, or for a `Resume` that answers no pending read or brings an interrupt the guest cannot take, and `DEAD` once the process is ending |
| 24 | `GuestRead` | copies `r10` bytes, at most 4096, from guest physical `rsi` of guest `rdi` (`READ`) to user address `rdx`. A range outside guest RAM or an unusable address answers `BAD_BUFFER` |
| 25 | `GuestWrite` | like `GuestRead` in the other direction, with `WRITE`. Answers `NO_MEMORY`, with no byte written, when the arena has no frame for a page |
| 26 | `GuestAttach` | gives guest `rdi` (`EXECUTE`) the device granted under generation `rsi` and writes 112 bytes of facts about it to user address `rdx`. Answers `BUSY` once the guest has started or a guest has the device, `LIMIT` for a guest with more than 3 GiB of RAM, `NO_MEMORY` when the arena cannot hold all of that RAM, `DENIED` outside the grant and `IO` when the device or its isolation refuses |
| 27 | `EventRaise` | advances the count of the process event `rdi` (`WRITE`) names and wakes its waiters as `EventSignal` does. Returns 0, never the count. Answers `DEAD` once that process is ending or gone and `LIMIT` at the last count |

Device calls authorize the caller against the queue lease and its generation. A network call finds
the generation in its queue handle, so it also resolves that handle, once per call under the table's
lock. A waiter rechecks the lease when it wakes. Device, event and guest calls return the negated ring status
on refusal.

Each process owns one event count starting at one. A coordinator observes the count
before testing its own shared predicate. If the predicate is false it can sleep until
the count changes. Publishers store their results before advancing the count. A
notification can cover several results, so waiters test the predicate again. The
wait-list lock covers the final count check and registration. No pointer from ring 3
is used as a wait key.

A process waits on its count in two ways: a thread sleeps in `EventWait`, or an `EventRead` stays
pending on the ring and completes in `RingWait` beside the ring's other operations
(`kernel/src/queue/event.rs`). `EventRead` checks the count and takes its pending slot under one
hold of the pending table's lock. An advance changes the count first and then takes that lock to
look for a pending read, so the read sees the new count or the advance sees the read. It wakes the
ring only when it finds one.

`EventOpen` gives the process a handle to its event, and only such a handle lets another process
raise it. The handle may enter any world through a channel. It is a weak name: it keeps nothing of
the process alive, and a raise answers `DEAD` once the process is ending or gone. A raise returns no
count, so the holder learns only whether the process still lives. A process with an event handle in
its table cannot be captured in a snapshot.

A raise costs the same however many threads the process parked. It wakes at most one thread in
`EventWait` and one in `RingWait`, marking each wait queue, and the first thread to leave its wait
there wakes the others in its own context. Raises are not limited in rate and a handle cannot be
taken back while the process lives. A holder that raises without pause can keep the count moving, so
the process wakes each time it waits, and can contend for the locks its waits take. The raises run
on the holder's own processor time, and the woken threads on the process's.

An unknown number answers `-ENOSYS` (`-38`) and is counted for the service worker to report. Calls
run in the calling thread's context with interrupts on.

Calls 5 to 7 are the synchronous half of call and reply (`kernel/src/queue/call.rs`). A
synchronous call is admitted as a ring `ChannelCall` is, but its cell and staging lie in the calling
thread's record, and the reply right names that thread: a call word carries a tag bit telling a
thread cell from a pending slot, beside the slot and the cell generation. A thread blocked in
`Receive` waits armed on its endpoint with the sequence of its wait. A call that pops such a reader
claims its wait and places it on the run queue (`thread::wait_handing`). The scheduler still
selects the least-served subtree. The server inherits the caller's entity and the root caller's world
account. The actual receiver checks the message it dequeued, including calls that were
already queued. A loan names the immediate and root call generations and its chain depth. Dispatch and
charge check each intervening loan and call generation and the paying world's liveness. A chain
may contain at most 16 calls; another synchronous call returns `LIMIT` before admission.
Delivered service also debits the
root thread's lag. The debit survives a race with parking or wake placement and is
applied to the thread once. A matching reply closes the interval before waking its caller.
A blocked borrower releases its payer hold and validates again
on placement. The caller waits on its
cell until an outcome, its deadline or a kill. A deadline or a kill moves the cell to `TimedOut` or
`Cancelled` through the same transition as a ring call's, writing `DELIVERED` when the server had
received it; when the peer decided the call first, or is copying its reply in, that outcome stands
and the caller takes it. A woken `Receive` takes itself off the endpoint, reads, and passes the wake
on when it does not take the head message. A message too large answers `TOO_SMALL` with its size in
the descriptor's counts. `ReplyReceive` is `Reply` followed by `Receive` in one call. `RingWait` blocks on the ring's wait queue
until a completion is posted or the earliest deadline passes, and file work goes to the service
worker (section 9). Every thread waiting on a ring returns once a completion is posted, since any of
them may be the one to reap it. A waker outside the process (a write or a peer's close that readies
a read, a call's outcome, a kill's answer, finished file work, an advanced event) wakes only
the oldest linked waiter and marks the ring; the first thread to leave its wait after that serves every ready read and wakes
the other waiters in its own context. A linked thread always reaches that step, woken, timed out or
stopped, so the one wake is not lost. The waker's own work is the same however many threads wait;
it still contends for the ring's wait-list lock with them.

### Native snapshots

A snapshot holds the process continuations, event counters, sealed backing objects, accessed-page
bitmaps, handle slots, ring contents and buffer 0 in the root arena. It admits one thread per
process, no registered buffers and no foreign or cross-process writable mappings. A live handle may
name four things. A writable sealable object must be mapped by its process, and the snapshot
records its first mapping. Verus checks that search: a later mapping of an object becomes an alias
of its first record, which is never an alias itself, and `Restore` admits each origin the capture
chooses. An object sealed read-only needs no mapping. Its contents are kept once
per process image, and a clone whose colours can host them gets a read-only object of its own over
the same frames, so it copies nothing; a recapture of that clone keeps the same frames again. One
handle of the world may name its guest. One handle of each process may name an endpoint, whose
queue and peer stay behind: the clone's slot keeps its rights and answers `DEAD`, except the one
`WorldClone.second` fills. That move is the clone's last step that can refuse, before any thread
runs, so a refused clone leaves the endpoint with its caller. Any other reference refuses the
capture. The snapshot preserves generations and retired slots. Only when `Checkpoint` returns a
positive clone identity, XOR each saved handle once with the translation at ring offset 32 to
address the new table. Clones retain the original virtual addresses. Each gets new tables, a new
key and stream, and an epoch based on the captured clock, rounded up to its precision. Sealed pages
with compatible colours remain shared. The private initializer stays copy-on-write. A locally
mapped writable sealable object stays copy-on-write when the child's colours can host its sealed
source, including when retained handles or aliases name it. The child prepays its data frames. A
mapped write, memory copy or seal promotes the whole object under the child's exclusive mapping
permit. The promotion takes the sealed source and prepaid frames together, leaving the object
marked as promoting. The kernel copies its pages, checks all aliases, replaces their source leaves
with read-only child leaves and waits for the source TLB flush. It then enables writes on the child
aliases that requested them, waits for that flush, installs the child's frames and releases the
source. Refusal before replacement restores the same deferred backing. Other writable objects copy
eagerly. A recapture saves the child's current bytes.
Snapshot capture holds an exclusive permit on the source world's mapping gate. Mapping changes,
space loans and returns, process commits, revocations and teardown hold read permits from that
world. A pending capture prevents new readers; it scans aliases after existing readers leave.
Spawn into a descendant takes the source permit before the target permit.
The kernel restores all processes before allowing any to return to user mode.

### Recorded worlds

`WorldRecord` starts a clone whose every input through the kernel is written to a log before the
world can see it (`kernel/src/world/recording.rs`). What a processor shows ring 3 and cannot trap,
such as its random-number instructions, is not in the log (`docs/statements.md`, Clock, Limit). A
snapshot fits when it is resident and has one process, one thread, no descendants, no raw time right
and no guest. Any other answers `DENIED`, so no world is recorded in part.

A recorded world may use only what the log can hold. The calls are `Exit`, `ThreadExit`,
`RingEnter`, `RingWait`, `ThreadBase`, `Call`, `Receive`, `ReplyReceive`, `Uptime`, `EventWait`,
`EventSignal` and `Checkpoint`. The operations are `Echo`, `Uptime`, `Duplicate`, `Close`, `Timer`,
`Cancel`, `Random`, `MemoryCreate` without flags, `MemoryCopy`, `MemorySeal`, `Reserve`, `Map`,
`Unmap`, `ChannelCreate`, `ChannelRead` and `ChannelWrite`. A closed staged space gives its objects
back whenever the reaper reaches it, so `SpaceCreate` is not among them. Every other call and
operation, and any added later, answers `DENIED`. Handles do not move in either direction. A writer
or replier that names one for a recorded world is refused, and a queued message that already carried
one answers `DENIED` to its reader. No process is spawned into such a world and no device is lent or
granted to it.

The log is a byte ring over a sealable memory object of the root, which no other world can map. The
kernel keeps a reference and a writer on it, so closing its handle does not free it and a seal
answers `BUSY`. The root gives each log an object of its own; two logs over one object overwrite
each other, which harms only the root's own records. The kernel and the root each have a position,
counted in bytes from the start of the stream; a byte lies at its position modulo the object's size.
The kernel never reads a recording back, and `LogAdvance` refuses a root position below the last one
or past the kernel's.

The stream is a run of `native_abi::replay` records, the format of the block receipts in section 8.
Sequence numbers start at 1 and rise by one; a replay that begins at a later `Start` goes on from
the number that record has. `Record::prefix` splits the first record off a stream and
`Event::decode` checks its payload. Integers are little endian.

| Kind | Record | Payload |
|---:|---|---|
| 1 | `BlockCommit` | a block receipt, never in a log |
| 2 | `Start` | 80 bytes: the ring, entry and time page versions and the flags (`u32` each), the clone identity, the world time it starts at, the 32-byte world key, the snapshot's 16-byte identity |
| 3 | `Time` | the world time now served |
| 4 | `Completion` | the 32-byte ring completion, its zero last word replaced by the pending slot it came from, counted from 1, or 0 for one answered at once, then what a successful `ChannelRead` left in buffer 0 |
| 5 | `Return` | the call number and `rax`, then what `Call`, `Receive` or `ReplyReceive` left in buffer 0 |
| 6 | `Random` | up to 256 bytes of a draw |
| 8 | `End` | the ending's kind and detail, as `Wait` reports them |
| 9 | `Reply` | the status (`u32`) of the reply half of a `ReplyReceive` |
| 10 | `Pending` | nothing: a submission that waits, which a later `Completion` ends |

Bytes from buffer 0 are the descriptor's 32-byte header and, on success, the message. Bit 0 of the
flags of a `Start` says that the world has an endpoint whose peer is outside it, bit 1 that the
record is a later one, and any other bit is refused. A `Start` comes
first and `End` last. Between them each call writes a `Time`, the completions and random bytes in
the order the world gets them, another `Time` after each wait and a `Return`. A `Reply` stands
before the receive that follows it: whether its right is spent depends on the caller outside, and
the world itself learns only that it was refused. A refused call outside the list above leaves no
record, since the refusal never varies. The log does not tell a channel with both ends inside the
world from one that reaches outside: it holds every message read, and the only endpoint with an
outside peer is the one `WorldRecord` moved in.

Before a call is served, and again after each wait, the thread hands over what it wrote and waits
until the log has room for the most a call can be told before it next waits, and for the `End`. That
bound is `native_abi::replay::TURN_BYTES`. So an append allocates nothing and cannot run out of
room. A kill ends the wait, and the world's teardown writes `End` in the room kept for it. The
records of a call become the root's before the thread returns to ring 3. A leaf lock
guards the writer's position and sequence and encloses no copy; only the world's one thread writes,
and the reaper once that thread is gone.

**Before anything leaves.** The records become the root's earlier where someone outside could learn
of them. The thread hands over all it wrote before a `ChannelWrite`, a `Close`, a call or a reply
takes effect, before it gives up a call at its deadline or in a kill, and before a wait in which it
may sleep. So a message that depends on an input is never seen outside before that input is in the
log the root can read. A dying world logs no more inputs, so it sends nothing either: those
operations answer `CANCELLED`, which no program sees. Only a read is seen first. Taking a message
makes room in the queue, and taking a call marks it as taken, or abandons it where a policy refuses
its reply right, before the records of the turn that read it are the root's. A recorded world makes
no ring calls, and a read or timer that ends by `Cancel` or a deadline shows nothing outside.

**Later starts.** A recorded world can be captured at every `Checkpoint` it stops at. Such a capture
gives its identity to the log while the world is still parked. As the world leaves the checkpoint,
it writes a `Start` with bit 1 set, which names the newest snapshot taken there and gives the key,
the identity and the served time the world goes on with. It stands before the `Time` of the turn
that leaves and in the room of that turn. A snapshot whose capture is not finished when the world
leaves is not named, and a world that was not captured writes nothing. A snapshot keeps no queue, so
a world that then holds an open endpoint other than the outside one writes no later `Start` either,
and its log replays from its earlier ones.

A clone of the named snapshot is the same world from there on, so nothing may tell the two apart.
The snapshot has the handles, the ring, the memory, the world time and the place where the kernel
next puts a mapping. It has no registers. So the captured world leaves the checkpoint through the
same entry as the clone (`user::go_on`), with its general and extended registers as a new thread has
them. A capture is admitted only where a thread could start, and so is that `Start`.

The log's handle cannot be copied or moved. Closing it, or the end of the root process that holds
it, ends the recorded world first, so no world runs on unlogged. A pending `LogAdvance` then answers
`DEAD`. Once a world is dying nothing more is logged but its `End`, so a log is always what the
kernel told a live run and then how it ended.

### Replayed worlds

`WorldRecord` with `REPLAY` starts another clone of the same snapshot and runs it against a log
(`kernel/src/world/recording/replay.rs`, `kernel/src/queue/replay.rs`). The clone takes every logged
input from the log, does everything else itself, and is held to the log at each record a recording
would write there.

**Start.** The root puts the `Start` record at byte 0 of the object before it submits. The kernel
reads it first and answers `DENIED`, before a world exists, unless it is a valid `Start`, with
number 1 or with bit 1 set and a number below 2^63, whose ring, entry and time page versions are
this kernel's, whose snapshot identity is the one named by `handle`, and whose time is on the
snapshot's grid and not before its capture. A snapshot draws its identity when it is captured or
loaded from the volume, and an import has the one its stream names. So a log replays only from the
snapshot it was recorded from or an import of it, as long as each stream the root imports is one a
kernel exported. The clone takes the key, the identity and the time from the record. If the recorded
clone was given an endpoint, the replay has one in the same slot whose peer is closed: nothing sent
on it can arrive anywhere, and the kernel knows it as the one endpoint the log answers for.

A replay that begins at a later `Start` is not a new clone to its program. `Checkpoint` answers 0,
the ring page keeps the translation it was captured with, the time page has the identity of the
world as its generation, and the next placement is drawn where the captured world would draw it. The
time must be the capture's own, and a key that does not fit the snapshot's handles is refused. A
replay that began earlier and meets the record as it leaves the same checkpoint compares the
versions, the key, the identity, the time and the endpoint with its own and stops if one differs. It
stops too if it is parked where no capture is admitted: no kernel wrote a later `Start` there, and
its thread would enter ring 3 at a place nobody checked. A clone, stored and imported ones included,
checks that place before it has a thread. The replay does not compare the snapshot, which exists
only where the recording ran.

**Handing the log over.** The positions keep their owners and change their work. The root writes
records at their positions, modulo the object's size, and hands them over with `LogAdvance`, at most
the object's size past the kernel's position. The kernel's position says what it consumed, and so
which bytes the root may fill again. A thread waits only at the start of a turn, until the records
up to the next `Time`, `Return`, `Start` or `End` are there, and before it exits or retires on a
fault, until its `End` is there. A log that stops short leaves it waiting, and a kill, a close of
the log or a takeover ends the wait.

**Reading.** The root can write the object while the kernel reads it. The scan for the end of a turn
looks only at headers and decides only when to go on. Then each record is copied once into the log's
own record, and the copy alone is measured, decoded, checked for its sequence number and used. A
length beyond the longest record or beyond what was handed over is refused before the copy.

| Point | What a replay does |
|---|---|
| Call admitted, or a wait over | takes the next `Time` as its clock and never sleeps. A time below the last, or off the grid, stops it |
| Completion, `Return` | compares every word, and every byte left in buffer 0, with the record |
| `ChannelRead`, `Receive`, `Call` on the outside endpoint | checks its own arguments, then takes status, message and size from the record. A received call mints a reply right that no caller waits on |
| `ChannelWrite` on the outside endpoint | checks its own arguments and message, takes the status and sends nothing |
| Channels inside the world | executes and compares |
| Reply half of `ReplyReceive` | checks its own arguments, takes the status, and spends the right on `OK` and `PEER_CLOSED` alone |
| `Random` | takes the bytes |
| `NO_MEMORY` and `BUSY` answered at once, `NO_MEMORY` and `LIMIT` of a `Call` | returns the refusal and executes nothing, since free frames, other holders and the caller's own callers decided it |
| Every other operation | executes and compares |
| Ending | compares the kind and detail |

**Divergence.** The first record that does not hold ends the world: the kernel keeps which check
failed, kills the replay, and its thread retires instead of returning to ring 3. The last
`LogAdvance` answers `DEAD` with that record's number and the check. A log that ends in a kill may
end anywhere, so a replay that reaches it there is killed too, without a fault. A replay the root
kills early reports the last record it agreed with and no fault.

An answer that came from outside is an input, not a claim, so a changed message byte, random byte or
outside status is not found at its own record. It is found where the program's behaviour first
differs, if it does. A replay needs the frames its recording had: a refusal for lack of frames that
the log does not hold stops it. `Checkpoint` still parks a replay until the root resumes it, as it
did the recording. A program that was killed while it spun without entering the kernel spins in the
replay too, until the root kills it.

The log holds how a message, call or reply to the outside ended, and not its bytes. So a replay that
sends other bytes of the same length is not stopped there. The difference is found only where it
reaches a later record, or a digest that the root compares at a later checkpoint.

### Takeover

`LogTakeOver` turns a replay into the world it replays. The root says that it hands over nothing
more and names an endpoint whose peer is the world's new correspondent. The replay uses every record
it was given, and at its first need of one that is not there it goes on live and writes that record
itself, into the same log with the next sequence number. The stream stays one log from `Start` to
`End`, and a later replay of it from the same snapshot reaches the same states.

**The switch.** The log is `Fed`, `Claimed` while one takeover prepares, `Final`, then `Live`. The
operation moves it to `Final` under the writer's lock, and the root's position moves under the same
lock, so no byte is handed over after the end was read. The replay's own thread makes the last step,
when its position equals the root's and no check failed. It is the only thread that uses the log,
and it asks after each record and each wait. A thread that waited for more of the log is woken. At
the switch the kernel's position equals the root's, so all of the log's memory is room, which holds
the rest of any turn and the `End`.

**Positions.** The operation completes with the position H where the handed records end. The memory
before H may be written over from the moment the kernel's position reaches H, so a root that needs
those records keeps its own copy. From H on the root's position gives back room, as for a recording.

**The endpoint.** The world's outside endpoint keeps its handle, generation and rights. It takes
over the queue and the peer of the endpoint the root gave, which must have the rights the world's
handle has. The link is made when the root asks, so messages can queue at once, but the world reads
the log and not the queue until the switch. If the world has closed its endpoint by then, the peer
finds the channel closed. A reply right that the replay minted, or that the lost peer held, names no
caller and answers `PEER_CLOSED`. A program that read `PEER_CLOSED` from its log can find the
channel open again.

**Clock and random bytes.** World time goes on from the last time the log served and never goes
back. The time the world was gone is not seen by it. Timers and deadlines are kept in world time, so
each has what was left of it. Random bytes come from this machine's generator and not from the world
key, so they are not those the lost world drew after its last record.

A log can end after any record. What the replay does there:

| The log ends | The world |
|---|---|
| Before the `Time` of a call, or of a wait that ended | the call is served live, with a `Time` from the clock that goes on |
| After a `Time` | the rest of the call runs live in the same turn: due timers settle, then `RingEnter` serves the submissions and `RingWait` tries the parked reads |
| Between two completions, or after `Pending` | what the log completed stays completed, and what it left pending is settled live |
| Inside a draw of `Random` | the bytes the log holds are kept and the rest come from the generator |
| After a `ChannelWrite`, before its `Completion` | the message is sent to the new peer, whether or not the old one got it |
| After a read, before its `Completion` | the read takes the next message of the new peer |
| Inside a `Call`, before its `Return` | the call is sent to the new peer and waits for what is left of its deadline. If a `Time` after its wait is past the deadline it is not sent: it answers `TIMED_OUT` with `DELIVERED`, since the lost peer may have taken it |
| Inside a `Receive` or `EventWait` | it waits live, for what is left of its deadline |
| Inside a `ReplyReceive` | before the `Reply` the reply answers `PEER_CLOSED` and its right is spent, since its caller is gone; after it the receive goes on live |
| Before a `Return` | the call returns what it computed |
| After a `Return`, or before an ending | the program runs on, and its next call or its ending is the first record it writes |
| At an `End` | the world ends as the log says, and nothing goes on |
| Inside a record | the replay stops with the check `FORMAT`; the root hands over whole records |

A read that waits in a replay is not armed on its endpoint and stays marked ready. The first look at
the pending work after the switch tries it, and arms it if there is nothing to read. The thread
sleeps only after that look, so no message that queued before the switch is missed.

**What the new peer must do.** An output whose completion the log does not hold leaves again, so the
peer drops a repeated one. A message that the lost world took but did not log is not in the log, so
the peer sends it again. The records before an output are always the root's first, so a root that
keeps its copy of the log before it lets an output go further loses no input that the output depends
on. The kernel does not know of the lost world: the root sees to it that only one of the two is
heard.

A replay that was captured at a checkpoint and goes on live there writes its own later `Start`, so a
world that was taken over can be followed from its later snapshots as any recorded one.

**Endings.** A world killed after the log is used up gets its `End` written, also if it had not yet
gone on live. One killed before that ends as a replay the root kills early, with no `End`.

### Exported snapshots

A snapshot can leave the machine through memory (`kernel/src/world/snapshot/transfer.rs`).
`WorldExport` writes a stream and `WorldImport` makes a snapshot from one, here or on another
machine that runs the same ABI versions on a like processor. Both keep the identity that was drawn
at the capture, so the log of a recorded world replays on any machine that imported the snapshot its
`Start` names.

| Bytes | Content |
|---|---|
| 0 to 107 | `native_abi::snapshot::Header`: `WZSN`, the versions of the format, the ring, the entry block and the time page (`u32` each), the identity of the base, zero for a whole snapshot, the identity of the snapshot, and what it depends on in the processor |
| 108 on | the stream `WorldSave` archives, accessed bits included, each page behind a tag |
| last 32 | the SHA-256 of all before it |

A page is all zeros (tag 0), its 4096 bytes (1), or the page that the base has at the same address
of the same process (2). A page that lies outside the first mapping record of its object is never
taken from the base, and neither are the ring page and buffer 0. There is no dictionary: the stream
is written once from start to end and read the same way, so neither side needs memory for it but the
object.

**Processor.** The header holds the number of cache colours (`u32`), the enabled extended-state
components (`XCR0`, `u64`) and the eleven feature words of `CPUID` leaves 1, 7 and `0x8000_0001`,
which the boot processor answered as it started. An image depends on the colours, since its frame
grant is a mask of them, and a program on the rest, since it may have chosen its instructions by
them. An import compares all of it with its own machine and answers `UNAVAILABLE` where one word
differs, before it allocates anything. Nothing is translated. What the words leave out is under
Replay limits in `docs/statements.md`.

**Hostile streams.** The root can write the object while the kernel reads it, and the bytes come
from another machine. Every value is copied once, and the copy alone is hashed, checked and used.
The loader is the one that reads a stored image. It bounds each count, extent, handle, ring cursor
and bitmap before use, and a page of the base is found by the lookup `WorldDiff` uses. All of it is
charged as it is read, so a stream that claims more than the root's arena covers ends in
`NO_MEMORY`. The snapshot gets its handle only after the last byte was read and the digest agreed;
until then a refusal drops everything. The digest finds damage and not forgery: whoever writes the
stream can name any identity, so the root checks where a stream came from. A root that imports an
altered one can hold two different snapshots of one identity, and then a log or an increment made
for one is taken for the other. That gives no world a right it lacked, and only the root is misled.

A stream can hold code. Its executable pages are sealed against the quota the caller names, so an
import makes no more code than `MemorySeal` would with the same handle.

Both operations hold the snapshots and the object by counted references and no spin lock, and move
512 bytes at a time, so the thread stays preemptible. Before each page they look whether the calling
process is dying, and then give up with `CANCELLED`, which no program sees.

### World digest

`WorldDigest` hashes a resident snapshot, so two worlds parked at the same point can be compared
without mapping either. It hashes the stream `WorldSave` would write, except the accessed bits of
each working set: the processor and the reclaimer change those without the program. The stream has
one meaning, so equal digests are equal snapshots in all that it holds:

- the ABI versions, the frame grant, limits and clock policy, and the time served;
- each process's continuation and event count, its table mixer, and the kind, rights, generation
  and position of every handle;
- the ring cursor, the drained ring's payload and buffer 0, which hold every completion still
  unread;
- every mapping with its access, backing and bytes, the objects its handles name, and the counter
  that the next placement is drawn from.

It does not hold what a snapshot does not hold: messages queued on an endpoint and whether its peer
is open, how far the world's generator has run, and the
registers of the parked thread other than its instruction pointer, stack pointer and thread base. A
difference in one of those shows only once it reaches a record or a later digest. The identities of
the snapshot and of the clone are left out, since they name the copy and not its state. A snapshot
with a guest is refused, since the stream has no form for one.

The walk holds the snapshot by a counted reference and no spin lock, and reads each page in pieces
of 512 bytes, so the thread stays preemptible for as long as a large world takes, as in
`WorldSave`.

A log holds no digest. A digest needs a parked world and a capture, which the root asks for from
outside, so there is no point in the stream that a replay could check one at by itself, and a later
`Start` names a snapshot and not its digest. The root
compares the digests of two captures taken at the same `Checkpoint`.

### Guests

A world owns at most one guest, a machine with one virtual processor and its own RAM
(`kernel/src/guest.rs`, over `wost::arch::current::vmx`). The world's arena pays for the guest's
control pages when it is made and for each page of RAM when the guest first touches it or its
monitor first writes it. The handle carries neither `DUPLICATE` nor `TRANSFER`, so the guest stays
with the process that made it and ends when that handle closes. A call in progress holds a
reference of its own, and the last reference frees the guest outside every pool lock. Only then may
the world make another.

One thread uses a guest at a time. The calls and a capture try a thread lock and answer `BUSY` when
another thread holds it. User memory is copied through a 4096-byte kernel buffer while the lock is
free, because making a clone's page writable can block. `GuestRun` holds it for the whole run and
asks after every host interrupt whether the process is ending.

The guest's time stamp counter reads the world clock's nanoseconds times the calibrated rate. A
world with raw counter access gets the processor's counter plus a fixed offset from the world's
epoch. A trapped world is served its rounded clock on each read. A deadline becomes the first
counter reading at which the world clock has reached it. Without a trusted clock `GuestRun` answers
`UNAVAILABLE`.

A capture freezes a started guest into the root arena and answers `BUSY` for one that is running or
never started. A clone's guest starts from that image, at a cost that does not depend on its RAM,
and its counter goes on from the clone's clock. A clone whose colours leave out any the image uses
gets a copy of the image instead, and its arena pays for it. A guest is never saved to a volume.

### A device owned by a guest

At boot `kernel/src/passthrough.rs` takes one PCI function that the kernel does not drive and holds
it for a guest. It is the first function, in enumeration order, that meets all of these:

- it is not one of the NVMe controllers that storage tried, up to the one it chose, and no other
  driver holds it;
- it is an endpoint alone in its slot, on bus 0 or directly behind a bridge on bus 0 that is also
  alone in its slot, so its requests reach the remapping unit under its own number;
- it has a function level reset and MSI-X, and it is not a display;
- all its BARs are memory, fill whole pages and fit together in a window of 256 MiB.

`libs/pci-config` decides which functions stand alone. `libs/guest-cpu` decides where the BARs go,
how many messages may wait and how fast they may come.

The function is reset before its first use and after each use. A reset waits up to 100 ms for the
function's own requests to end, waits 100 ms after it, and gives the function a second to answer.
Memory decoding must have gone off by itself, which shows that the reset took place. The kernel then
restores the BARs and leaves snoop bypass and phantom functions off. The function gets a new token
for bus mastering only from a reset that succeeded.

`DeviceGrant` gives the function to one child world under a new generation, and `GuestAttach` gives
it to that world's guest before the guest starts. The attach first fills all of the guest's RAM
from the world's arena, 2 MiB at a time. It then maps the BARs in the nested tables, uncacheable
and never executable, from guest physical `0xe0000000` upwards. The requester's DMA domain shares
the guest's nested tables below their top level, so a device address is a guest physical address,
and the domain holds the guest's RAM and nothing else. The guest's memory is on loan to the domain
from then on and no call changes its tables. The facts are the identity, class and subsystem words
and, for each BAR, its guest address with type bits and its size. The pages that hold the MSI-X
table or its pending bits are not mapped, and an access to one ends the run like an access past the
end of RAM.

The kernel alone writes configuration space and programs one MSI-X vector through its own
interrupt-remapping entry. The handler masks the vector, marks the generation as waiting and wakes
the processor that runs the guest and any `DeviceMessage` of the world. The next entry of the guest
takes the message: it unmasks the vector and returns the `DeviceMessage` event to the monitor. A
message the device sends meanwhile stays in its pending bit and arrives after the unmask. A guest
can also aim its device's DMA writes at that entry, which the mask does not stop. After eight
messages that no run took, or 25,000 within 100 ms, the handler turns bus mastering off until the
next reset.

A guest with a device cannot be frozen, so a snapshot of its world answers `DENIED`. When the last
reference to the guest goes, the kernel removes the BAR mappings, turns bus mastering off, resets
the function, retires the domain with a drain and only then frees the memory. The function can then
go to another guest. If the fence, the reset or the retirement is uncertain, the function is never
used again. If the fence or the retirement is, the guest's frames and tables stay out of use too.

### Virtual processor entry

`wost::arch::current::vmx::Guest` is guest RAM from physical address zero and one virtual processor
in 64-bit mode, for an Intel processor with VMX, nested paging, true controls and the preemption
timer. `supported` refuses any other processor, and one whose L1 data cache a guest could read or
whose branches a guest could steer. Every exit clears the branch history and refills the return
predictor before the first return. The
rules that need no hardware are in `libs/guest-cpu`: the CPUID answers, which control register bits
and model-specific registers the guest may have, how events are delivered again, the form of a
nested entry, and the place and messages of a device the guest owns.
Verus checks the nested entries, the control registers, the model-specific registers, the events
given to a guest and the rules for its device in `guest-cpu`.

`run` keeps the guest on a processor for one interval at a time. An interval disables interrupts,
enters VMX root operation, loads the control structure, swaps extended state and enters the guest.
It ends by clearing the control structure and leaving root operation, so nothing of the guest stays
on the processor and the thread may resume it on another. A host interrupt ends the interval with
the interrupt still pending. The processor then delivers it through the native table, and the
caller's `proceed` decides whether the guest goes on. An NMI or machine check that arrives while
the guest runs is terminal, as it is natively. An interval writes only the host fields that differ
from the last ones written, and drops cached nested translations when the guest last ran elsewhere
or its tables changed under it.

The engine answers CPUID, control and debug register, model-specific register, time stamp counter,
`HLT` and cache exits itself. `run` returns for port access, a halt, an open interrupt window, a
deadline, an access past the end of RAM, a page the arena cannot supply, and a shutdown, which
includes any attempt to leave 64-bit mode. String port access is unsupported. Breakpoint registers
hold what the guest writes and never arm. An interrupt handed to `run` stays pending until the
guest can take it, and is held again when an exit cuts its delivery short. The time stamp counter
is the processor's plus an offset, or a value the caller serves on each read.

`mm::nested::NestedSpace` holds the memory. The processor walks four levels of tables whose entries
alone name the frames below them. A page is absent until the first touch, which takes a zeroed
frame from the guest's arena. `freeze` copies the touched pages, their tables and the processor
state into another arena as a counted `GuestImage`. `restore` links the image's top table into an
empty space without write permission, so its cost does not depend on RAM or on what the image
holds. Reads then go straight to the image. The first write below a shared entry copies the tables
on its path, at most three, and the one page. Dropping a guest frees what it owns. The last holder
of an image frees the image.

The opt-in `vmx-smoke` image runs a small 64-bit guest that writes and reads ports, checks a masked
CPUID leaf, halts, and counts interrupts. It then freezes the guest and runs four copies against
the same image, each with its own count.

### Devices of a box

`libs/box-platform` models the machine a Linux guest sees. `Platform` is the whole of it: plain
`Copy` data with no pointer, so a clone of the process that holds it carries the devices unchanged.
The caller passes each port access with its width and the current monotonic nanoseconds. No model
reads a clock. `next_deadline` names the next time `advance` has work to do. After a timer
tick the guest has as long to itself as it took to serve that tick, up to the end of its handler,
where it unmasks the line. A guest whose handler takes longer than the period still makes progress,
and periodic ticks it was too slow for are dropped.

The guest has one processor and reaches every device by port I/O. It has no APIC, HPET or MMIO.

| Ports | Device | Interrupt |
|---|---|---|
| `0x20`, `0x21`, `0xa0`, `0xa1`, `0x4d0`, `0x4d1` | 8259A pair with edge and level control | |
| `0x40` to `0x43`, `0x61` | 8254 channels 0 and 2 | 0 |
| `0x3f8` to `0x3ff` | 16550A | 4 |
| `0x70`, `0x71` | CMOS clock, read-only and without alarms | |
| `0x600` to `0x60f` | ACPI event, control, 24-bit timer and one GPE block | 9 |
| `0xcf8` to `0xcff` | PCI configuration mechanism 1, and reset at `0xcf9` | |

A read of any other port returns all ones and a write to one does nothing. Port `0x64` has no
keyboard controller behind it and accepts only the reset command. `acknowledge_interrupt` samples
the request line and takes the vector in one step. A request withdrawn before then yields no vector,
so the pair never delivers a spurious interrupt 7 or 15.

PCI bus 0 holds a host bridge at device 0 and up to three virtio devices at devices 1 to 3, on
level-triggered lines 5, 10 and 11. Each virtio device has one 256-byte I/O BAR that holds the
common, notify, ISR and device configuration regions, and no MSI-X capability. A guest can move the
BAR, but a fixed port keeps its own device. The device kinds are block, network and entropy.

A device that the guest owns is device 4 on line 12. The model shows its identity, class,
subsystem and BARs, an interrupt pin and no capabilities, so Linux drives it by its legacy
interrupt. Writes to its BARs and command register change the model alone, and the registers stay at
the address the kernel mapped them at. The ACPI tables list that window as uncached memory.
`raise_message` latches the line and the acknowledgement of the interrupt drops it, so a message
that comes while the guest serves the last one raises the line again. The interrupt disable bit
holds the line down and keeps the latch.

After a queue notification the monitor calls `next_request` until it returns nothing. A request
carries its operation, its data segments and a token. The model consumes the block header and the
frame header, and answers malformed sector ranges and unsupported commands itself. `finish` consumes
the token, so a request finishes at most once, in any order. A token from before a reset of the
device completes nothing. The guest's processor stays stopped from `next_request` to `finish`. A
frame is 14 to 1514 bytes, so a full frame with a VLAN tag is dropped. A chain holds at most 34
segments, and the block device advertises 32 for data. `libs/box-queue` holds the rings, the walk of
a chain, the mapping of each byte of a request to its guest address and the choice of which disk
requests are allowed, and Verus checks them.

`write_acpi_tables` fills one page that belongs at guest physical `0xe0000`, inside the range the
boot memory map reserves. Linux scans that range for the root pointer. The page holds the RSDP,
XSDT, FADT, FACS and DSDT, and the 16-byte generation identifier at its end. The DSDT describes soft
off, the PCI root with its interrupt routes, and the generation device. `change_generation` writes a
new identifier and raises the general-purpose event whose method notifies that device, which makes
Linux reseed its random generator.

### The monitor of a box

`witness/ring3` builds a second ring 3 program, `bedrock-boxes`, from `src/boxes.rs`. The image
builder puts it on the boot partition under the name of the witness, so the kernel and the flat
loader start it unchanged. Its entry argument picks one of six roles: the world manager in the root
world, a box monitor, the media driver, a network driver for each of two devices, or a report.

`box_monitor.rs` is the monitor, one thread in the box's own world. The manager maps three sealed
views into it at spawn: the kernel, the initial file system and the root image. The first message on
its one channel gives their sizes and the wall time. The monitor creates its guest with 128 MiB of
RAM and stages Linux through `libs/linux-boot`, with the ACPI page from `libs/box-platform` and a
seed and generation identifier from `Random`. It unmaps the kernel and the initial file system once
they are copied. The command line is `console=ttyS0 loglevel=5 nolapic tsc=reliable
io_delay=none panic=-1` with an early console on the same port. `loglevel=5` keeps the boot from
spending most of its exits on its own log. `nolapic` holds because the platform has no APIC,
`tsc=reliable` because no second clock is fine enough to judge the counter by, and `io_delay=none`
because the models need no pause and each write to the delay port is an exit.

The loop runs the guest until an exit or the earlier of the next device deadline and two
milliseconds, and passes port exits to `Platform`. It looks at the channel whenever the world's
clock has moved, which is once a millisecond. An interrupt goes in with the next run when the last
exit allows it, and otherwise the run asks for a window. A halted guest with nothing pending puts
the monitor to sleep on the ring, on a channel read beside a timer for the next device deadline.

Every device request completes before the next run. A block read copies from the mapped root image
and a write fails. Entropy comes from `Random`. A transmitted frame becomes one channel message, and
a received one goes into the next receive buffer. A frame without room on either side is dropped.
Console bytes that the channel does not take stay in the monitor, and then in the serial port.

A box that owns a device gets the generation of the grant in its first message. The monitor attaches
the device before it stages Linux. A sleep of a halted guest then also waits on `DeviceMessage`, and
the monitor runs the guest once after each sleep to take the message. The event becomes one
`raise_message`.

On the order to checkpoint the ring is already drained, and the monitor calls `Checkpoint`. The
original goes on as it was. A clone rekeys its channel and guest handles, drops console bytes that
belong to the original, draws a new generation identifier and calls `change_generation`, which makes
its Linux reseed. Nothing else names the old channel, since no request spans a checkpoint. The
monitor exits when the guest powers off. A reset, a shutdown, an access outside RAM, an exhausted
world and an unsupported operation end it with an error.

### The world manager

`box_manager.rs` runs in the root world and alone creates boxes. It acts only on orders. An order is
56 bytes (`libs/box-order`): a verb, a box number, a trust group, the box to copy and a sequence
number, then an HMAC-SHA256 tag under the control system's key. `Verifier` checks the tag without a
data-dependent branch before it reads any field, and then requires a sequence above the last one it
admitted. `Order::check` decides whether an order may reach the boxes it names. Verus checks both,
and that an order has one wire form, with the keyed hash taken as given.

| Order | Does | Refused when |
|---|---|---|
| start | boots a box from the images and, for the first, freezes it as the common image | the number is in use |
| drive | boots a box that owns the spare device, and never freezes it | the number is in use, or no device is free |
| clone | copies the common image, or a running box between commands | the number is in use, or the running box is of another group or owns a device |
| stop | waits for the box's answers, powers its guest off and kills its world | the box is of another group |
| kill | kills the box's world at once | the box is of another group |

An order that names an absent box, would make a thirteenth or meets a shortage of memory, handles
or code quota is refused too. A refusal leaves every other box as it was: a new world is retired
with its channel. A copy or an image that would leave the manager less than 4 MiB for its own
reports counts as a shortage. When the first box boots and its image meets one, the box ends with
the refusal after its report. The kernel can refuse a snapshot or a clone for what a running box's
monitor holds or left pending. That ends the box as crashed, and no other.

A box belongs to one trust group for life. The common image is taken after the guest reports itself
ready and before anything is typed into it, so it holds nothing of any group. The manager asks the
monitor to checkpoint, freezes the world, takes the snapshot and resumes the world. A clone gets a
fresh channel through `WorldClone`. The manager gives a box 90 seconds to take what it is sent and as
long to answer, and then kills it.

The images, the key and the orders come from read-only boot media. A driver world on the fenced
VirtIO block device reads them in batches of 32 sectors, and the manager copies each batch into an
object of its own and seals it. The driver world ends once the media is read. Where the kernel
answers `UNAVAILABLE` for the block queue's memory, the manager reads the same bytes from
`BOXES.IMG` in the boot directory instead. Sector 0 holds the key, the wall time and the sizes, each
following sector holds one signed order and the text to type into the box, and the images follow.
The text carries no authority. There is no order listener on a network yet.

A second driver world drives the fenced VirtIO network device with one queue pair, or the 82574L
where the machine has no VirtIO one. Its worker thread is pinned to the queue's processor and takes
over the ring, so it serves both the channel and the queues. The two drivers share that loop and
the setup of the card (`nic.rs`) and differ in how they post, collect and send a frame. The
82574L's pads a frame to 60 bytes. On a
machine with neither device the boxes run without a network. The manager passes frames between it
and the boxes, and no box has a channel to another. Every guest has the same Ethernet address,
because a clone keeps the one its image booted with. The manager gives each box its own address on
the network and rewrites the Ethernet header and the ARP body in both directions. It passes only
IPv4 and ARP, drops a frame that does not come from the guest's address, and gives a box only frames
for its own address or for broadcast. Verus checks that filter (`box_queue::frame`).

The manager types text into a box as console bytes and reads whole lines back. It shows them on the
framebuffer and turns each `box: ` answer into a report (`witness::boxes::Report`). A report is the
exit status of a program that does nothing else, so it reaches the serial log as an `exit` record.
A box can lie about itself in its reports, and no decision about authority reads them.

A box's turn ends after 32 messages or once it has ended 32 console lines, and at most 32 lines of
one message are shown. A box earns a report for its first `box: ready` and for one answer to each
command typed into it. The manager ignores any other.

### Message rings in shared memory

`libs/packet-ring` carries messages one way between two programs that share memory and do not trust
each other. A ring has one producer, one consumer and a fixed number of equal slots, a power of two.
Both sides fix the slot count and the slot size when they are built, and neither reads them from
memory. A ring of zeros is empty.

| Offset | Written by | Contents |
|---|---|---|
| 0 | producer | messages published, `u32` |
| 4 | producer | not zero while the producer sleeps for room |
| 8 | producer | messages it lost because the ring was full, `u32` |
| 64 | consumer | messages released, `u32` |
| 68 | consumer | not zero while the consumer sleeps for a message |
| 128 | producer | the slots: length (`u16`), kind (`u16`), bytes |

Indices run freely and wrap at 2^32. Each side keeps its own index privately and reads the peer's
once per refresh. A peer index that is behind what this side already took, or more than the slot
count ahead, is a typed error, and so is a length above the slot. The consumer copies a message out
before anything looks at it, and reads no byte twice.

Both sides work in batches. `publish` and `release` store one index for many messages, pass a full
fence, and then read whether the peer sleeps. Only then does the caller raise the peer's event. A
side that finds nothing to do sets its own word, passes the same fence, reads the peer's index again
and sleeps only if that is unchanged. It clears its word when it wakes. The raise is not lost before
the sleep either, because the sleeper names the event count it saw before its last look.

A program reaches a ring through `SharedMemory` in `witness/rt`, with aligned 32-bit loads and
stores and bulk copies written in `asm`. It covers addresses from 2 GiB to 3 GiB only. No image,
first stack or kernel placement lies there, so no caller can alias a Rust object with it, and two
mappings of one page are sound. The next 256 pages belong to the code of packet filters (The door to
a packet filter).

### The network service

`witness/ring3` builds `bedrock-network` from `src/network_service.rs`. It runs a card for several
tenants, each with its own Ethernet and IPv4 address. `cargo xtask echo-check` starts it, and the
image builder checks its form on every build.

The supervisor runs in the root world. It takes the fenced VirtIO card, or the 82574L where there is
none, and starts two worlds. The driver's world has the loan of the card. The other world runs the
network stack of every tenant, and the card is never lent to it. The supervisor then starts up to two
programs for each tenant, each in a world of its own. Its table `TOPOLOGY` holds each tenant's
addresses and programs, and the TCP ports its packet filter lets through if it has one. The first two
tenants run an echo server on TCP port 7 (`network_echo.rs`). The first tenant has a second program
that takes over its listener. Each has a filter: the first tenant's passes ports 7 to 9 and is written
in eBPF, and the second's passes port 7 alone and is written in the form. The third tenant has no
filter, and its two programs attack the service (`network_hostile.rs`).

The supervisor first gives the driver the filters (`network_filter.rs`). The programs are assembled
or translated at build time. They lie in a shareable object of its own world with one mapper,
because three of them would fill a channel's 2304 bytes. The message that carries the object holds
the version, 1 (`u32`). When any tenant has a filter a second message without bytes carries the code
quota of the driver's world. The object has a slot of 1024 bytes for each of 8 tenants:

| Offset | Written by | Contents |
|---|---|---|
| 0 | driver | 1 once the filter runs, 2 if its program was refused (`u32`) |
| 4 | driver | frames the filter refused, modulo 2^32 (`u32`) |
| 8 | supervisor | bytes of the program, or zero for no filter (`u32`) |
| 16 | supervisor | the program, at most 1008 bytes |

The driver copies each program out once, checks and emits the copy itself with a random word of its
own, and maps the code (The door to a packet filter). It then closes the quota's handle. A program
it refuses costs that tenant its service: the driver gives it no frames, and the supervisor says so
and does not start its program. The other tenants run. A refusal by the kernel ends the driver.

The driver's world gets its quota from the root world's when it is created, one page for each filter
in the table, and none without filters. A program that is refused leaves its page unused. A driver
that turned hostile before then could seal that many pages of its own code, run them in its own
world and do nothing with them that its image cannot do already, since it holds every frame anyway.

One further message from the supervisor tells each side the tenants, and carries one end of the
channel that joins the two (`network_setup.rs`). Integers are little endian and addresses are in
network order.

| Offset | Contents |
|---|---|
| 0 | version, 2 (`u32`) |
| 4 | tenants, 1 to 8 (`u32`) |
| 8 | eight rows of 16 bytes: Ethernet address (6), prefix length (1), zero (1), IPv4 address (4), gateway or zero (4) |

The two then greet each other on that channel (`network_link.rs`). Both greetings are the version
and the tenant count, and each side refuses another count than its own. The stack's carries the
shared object and a handle to its event. The driver maps the object, closes the handle, answers with
its own event and raises the stack's. Both then close the channel.

The object belongs to the stack's world and has one mapper. It holds one ring from the stack to the
card and one ring of arrivals for each tenant. A slot has 1536 bytes. The ring to the card has 128
of them in 49 pages, a ring of arrivals 256 in 97 pages, and each starts at a page of its own. Every
message is one Ethernet frame, of kind 1.

The driver's pinned thread (`network_driver.rs`) works in passes. It copies each arrival into the
ring of the tenant whose address it bears, or into every tenant's for a broadcast. Any other frame
is dropped. Between the choice of the tenant and that copy the tenant's filter decides on the
driver's private copy of the frame, which neither the card nor another process can write. A frame it
refuses is counted and nobody answers it. A tenant without a filter takes every frame. The filters
of today pass ARP, and IPv4 to the tenant's address that is an ICMP echo request or TCP to a port of
the range. They drop the rest, with every fragment and every header that has options. A frame for a
full ring is dropped and counted in that ring's header. The driver then moves frames from the
stack's ring to the card while the card has room, rings the doorbell once and raises the stack's
event at most once. It does not check source addresses, which are the stack's to choose.

A pass that moved nothing ends in one sleep. `RingWait` returns for the card's interrupt or for the
process's event, since a `NetworkInterrupt` and an `EventRead` both stay pending on the ring. Each
names the last count its own completion gave. Before the sleep the driver arms the card, sets its
word in the stack's ring and looks at both again. Whatever comes after that look moves a count, so
the wait returns. With no room on the card it asks only the card for a wake and leaves its word in
the stack's ring clear. The first sleep may return at once and cost an empty pass.

A side that finds a bad index, length or message kind ends itself. When the stack's world dies its
object is revoked. The driver then faults on the next touch, or its raise answers `DEAD`, and it
ends. When the driver dies the stack keeps its object and its raise answers `DEAD`, which it
ignores. The supervisor waits for every process. Once the driver or the stack ends it retires every
world and ends with the exit status of the first. Any failure on the way retires what was started.
It retires the programs' worlds first, then the driver's and the stack's last, so a live driver
never touches the memory of a dead stack. An echo server that reads the message `STOP`
(`native_abi::witness::echoed`) closes that connection, serves the others it has to their end and
ends. Once the last program has ended the supervisor retires the rest and ends with
`SUPERVISOR_AGREED`. A program that ends takes only its own world and session with it, and the last
one of a tenant ends the tenant. Nothing is started again, so no session's place is opened twice. A
session the stack cannot open ends its program, which finds the channel closed.

### Sockets

A program reaches the stack of its tenant through a session. The supervisor starts the program with
one end of a channel and moves the other end to the stack with the tenant's number, so a program
never names a tenant. `libs/socket-abi` holds the layout, which both sides compile in.

The stack's process makes the session object, maps it and sends it over the channel with a handle to
its event. Both go with the 4 bytes of the version, 1. The program maps the object, answers with the
same bytes and its own event, and raises the stack's. Until then the session serves nothing. The
object belongs to the stack's world, has one mapper and is laid out so:

| Offset | Contents |
|---|---|
| 0 | requests, from the program: 32 slots of 64 bytes |
| 2176 | events, from the stack: 32 slots of 64 bytes |
| 4352 | 16 areas, one for each open connection: a ring from the program and a ring to it, each of 8 slots of 2048 bytes |

A request is 24 bytes: a word, then the index (`u32`), generation (`u64`) and random word (`u64`) of a
claim. An event is two words of 4 bytes. An unused field is zero, and any other form is refused.

| Request | Fields | Answer |
|---|---|---|
| 1, listen | port | 1, with a refusal or zero, after the listener's endpoint came over the channel |
| 2, adopt | area, claim | 2, with a refusal or zero |
| 3, close | area | 3, with the area, once everything sent before it is in the stack |

The refusals are 1 for a port that is zero or taken, 2 for no room and 3 for a claim. The messages of
an area are bytes (kind 1), the end of what one side sends (2) and, from the stack alone, a broken
connection (3). An end and the bytes before it share a ring, so they cannot pass each other.

A listener is a channel. The stack keeps one end and the program gets the other with `READ` and
`TRANSFER`, so it can read, close and move it but not write. Each connection the stack accepts is one
message there, the claim, and `adopt` binds it to a free area of the session that presents it. Only
sessions of the same tenant can adopt it. Outgoing connections and datagram sockets have no request
yet.

The stack (`network_stack.rs`, `network_sockets.rs`, `network_session.rs`) is one thread that works
in passes. It takes arrivals into the tenants' stacks. Then for each tenant it drops expired claims,
serves each session's requests, moves bytes between areas and TCP buffers, and offers new claims. At
last it moves the tenants' frames into the ring to the card. A pass takes at most one ring of
messages from each ring and answers each request once. It takes a message from an area only when the
TCP buffer has room for the longest one, and gives one only when the area has room, so a slow
program or peer holds up its own connection alone. Each peer is raised at most once for a ring's
batch, and only when it sleeps.

A pass that moved nothing sets its word in each ring whose lack of a message or of room ended the
work, looks at each again and sleeps in one `EventWait` until the earliest deadline: a stack's, a
claim's end or its next offer. With no room in the ring to the card only the driver or a claim ends
the sleep. The stack reads channels after a raise and otherwise at most every 10 ms, and never waits
on one.

| Table | Size | When full |
|---|---:|---|
| Sessions of a tenant | 2 | the supervisor opens no third |
| Listeners of a tenant | 3 | `listen` is refused |
| Claims of a listener | 16 | connections wait in its accept queue |
| Areas of a session | 16 | the program adopts nothing more |

| What ends | What follows |
|---|---|
| A program closes a connection | what it wrote still goes out; bytes that wait in the TCP buffer reset the connection, and bytes already in the area count as delivered |
| A program ends, or breaks the protocol | its adopted connections are reset and its session's pages go |
| Nobody adopts a connection within 10 seconds of the stack's accepting it | the connection is reset and its claim is refused |
| Nobody holds a listener's endpoint | the listener ends and its unadopted connections are reset, at the next connection, the next refused `listen` of the tenant or the end of a session, whichever comes first |

The stack knows that a program has ended when a raise answers `DEAD` or when the supervisor says so.
The supervisor first retires the program's world, then sends the order to end the session. The stack
answers with its counts: the messages and bytes of every copy between shared memory and its own. To
these the supervisor adds the kernel entries of the driver's world, the stack's and the first
tenant's second program (`WorldMetrics`), and the frames that each filter has refused, from the
driver's slots. The stack also counts the frames it took from a tenant's ring that bear neither the
tenant's hardware address nor broadcast. The driver gives a tenant no such frame. The supervisor
reports each number as the exit status of a program that does nothing else, so the kernel records
it. Ending a session unmaps its object, which is its last reference, so a program that still runs
faults at its next access.

The memory of the stack is fixed at start. Each tenant has 8 MiB of addresses from `0x5000_0000`,
which hold its `Storage` (4,482,816 bytes) and then its tables. `witness/rt` makes and maps those
pages itself (`Ring::place`, `Ring::place_zeroed`) and closes the object's one handle, so each
reference to them is the only one. The objects of the sessions follow the widest driver link in the
shared window. The world has frames for every session of its tenants and 64 handles per table, the
root's own limit. That covers eight tenants with every session and listener open.

A program uses `network_client.rs`: `listen`, `accept`, `read`, `write`, `shutdown`, `close` and
`wait`. Only `wait` and a request that needs an answer sleep, on the program's event. After a claim
the stack raises every session of the tenant, because any of them may hold the endpoint. `accept` asks
the kernel for the head of the endpoint, so a pass of the program costs one kernel entry beside its
raise and its sleep.

#### Shares

In each pass a tenant has one turn at its arrivals, one for each of its sessions and one at the ring
to the card (`network_share.rs`). A turn adds 32 KiB of credit, each frame or message takes its
length but at least 256 bytes of it and each request 4096, and the turn ends when the credit is gone
or nothing is left to do. A debt goes on to the next turn and unused credit is lost.

| A turn at | Takes at most |
|---|---|
| Arrivals | 32 KiB and one frame, in at most 128 frames |
| A session | 32 KiB and one request, in at most 128 messages of both directions, 8 of them requests |
| The ring to the card | 32 KiB and one frame, in at most 128 frames |

A turn at the card that a full ring cuts short goes on in the next pass with the credit it has left.
So the turns follow one another in a circle whatever the driver's pace is. Of two tenants that both
have frames to send, neither is charged over 36 KiB more than the other in any stretch of time. So
with `n` such tenants each gets one part in `n` of what the card is charged over a long time, and
more when others have less to send. A frame shorter than 256 bytes is charged as that many, because
it costs the card and the stack a place and a copy too. A session serves the two directions of an
area one after the other, and when it runs out of credit its next turn starts at the direction it
did not reach. So no connection of a program waits for another for good, nor one direction of a
connection for the other.

Beside its credit a turn costs a bounded amount: at most 16 claims for each listener, one raise for
each session and one look at each table. So a pass is bounded whatever the tenants do. A tenant's
turn at its arrivals and sessions comes in every pass, and its turn at the card after at most one of
each other tenant. Its frames then wait behind the at most 128 already in the ring. A program that
raises without pause costs the stack one pass without work and one look at its channels for each
raise that ends a sleep.

Memory needs no other limit. Every table and buffer above is fixed for each tenant, so a tenant that
fills its own gets a refusal and takes nothing from another. Nothing is shared between tenants but
the thread, the ring to the card, the card and the stack's handles, and the world has handles for
all of them at once.

Programs hand the stack bytes and never frames. Each frame that leaves is written by a tenant's
`Stack`, with that tenant's Ethernet and IPv4 source addresses.

A tenant can measure how long its own work takes, and that shows how busy the others and the card
are. The rules bound this delay and do not hide it. The stack tells a program nothing else of
another tenant: the counts of frames and copies go to the supervisor, and each `Stack` has its own
key, limits and counters. How the caches or the memory bus differ is not claimed. The wire and the
card's receive buffers are not shared out, so a flood from outside to one address can cost every
tenant arrivals.

#### Handing a listener on

The two programs of a tenant start with a channel between them. The supervisor sends each its end,
with 4 bytes `pair`, before it gives the session's channel to the stack. To hand a listener on, a
program moves its endpoint through that channel, with 4 bytes `port`. The claims that nobody has
read are in the endpoint and move with it. The successor answers with the same bytes once it has the
endpoint, and only then may the first program end, since a dying world takes what it has in transit
with it. The connections the first program adopted stay in its session and end with it. The echo
server hands its listener on after 16 connections and ends when the last of these has.

The stack takes no part and needs none: its end of the channel stays where it is. While the other
end moves, a write waits out at most five freezes, each one bounded step of the kernel, and then
answers `BUSY`. The stack keeps the connection and offers its claim again after 10 ms, as it does
when the endpoint is `FULL` of expired claims. A program that moves an endpoint without end
therefore costs the stack one write every 10 ms and loses its own connections after 10 seconds.

#### A dead tenant

A tenant is dead when its last program has ended. After the order to end that session the supervisor
sends one that retires the tenant. The stack then reads no more of its arrivals, ends its sessions
and listeners and resets every connection, also those a program had closed whose last bytes were
still on their way. The tenant keeps its turns at the card until these resets are in the ring, and
then the stack drops it. From then on its address answers nothing, ARP included. A peer whose
hardware address the stack does not know gets no reset and finds out by its own timeouts, and so
does one whose reset found the queue of 64 answers full. The driver fills the tenant's ring once and
drops the rest. The pages of its tables and the ring stay with the stack's world, which was given
them at its start, and nobody reads them again.

### The loss of a machine

`libs/takeover` decides which machine answers for a recorded world when the one that runs it may be
lost. It holds no clock, no address and no input or output: each call takes a message or a log
position and answers from a few words of state. `bedrock-takeover`, below, is the program that calls it.

A `Member` is one machine. Its role is the only thing that says whether a frame may go out.

| Role | Lets a frame out | Acknowledges | Claims |
|---|---|---|---|
| `Founding`, asks for term 1 as every machine does first | no | no | no |
| `Idle`, holds no world that may answer | no | no | no |
| `Alone` | yes | no | no |
| `Paired` with one standby | up to the position the standby acknowledged | no | yes |
| `Joining`, may still lack something that left | no | once it holds a base | no |
| `Following` | no | yes | yes |

**Positions.** A position counts bytes from the start of the world's one log, across snapshots and
takeovers, and is the end of a whole record, since `LogTakeOver` takes only whole records. The
position a kernel gives counts from the `Start` record its replay began at, so ring 3 adds where
that record lies. A machine holds a position when it has a whole snapshot, the `Start` record that
names it and every record from there to the position.

**Pairing.** A primary that is alone lets frames out before any other machine holds their inputs.
When it pairs, frames begin to wait first, and then it tells the standby the highest position that
anything let out so far depends on. The standby may claim only once it holds that much. A machine
that is granted a term as a standby counts all it held as let out, because the lost primary may have
done so. Until the standby has the pairing message and that much of the log, the loss of the primary
is the loss of the world.

**Terms.** A primary pairs once in a term, so at most two machines can claim the next one. A claim
only makes the machine ask the arbiter, and is never withdrawn. Until the answer the primary goes on
releasing and the standby goes on holding and acknowledging, so a false suspicion does not stop a
healthy pair while the arbiter cannot be reached. That is safe because a standby goes live only when
it learns of its grant, with all it ever acknowledged. A grant of a later term ends the role. If the
grant names the machine it is `Alone`, and otherwise it is `Idle` and its world must go. The
holder's own `Alive` message carries its grant and has the same effect, so a standby that was
dropped learns it from either. A machine joins only a term it had no part in. One that loses its
copy earlier draws a new identity and begins again, as after a restart.

**The arbiter.** `Arbiter` holds the newest grant. It gives the term after it to the first that asks
and answers every request with the newest grant, so a lost answer is had by asking again. A request
for term 0 only asks. The rest depends on three things that the arbiter's owner must provide:

- There is one arbiter. Two of them grant one term twice.
- It never forgets a grant while a machine that knew it still runs. An arbiter that restarts starts
  empty, and only after every machine that knew the old one has stopped.
- An identity names one run of one machine. A machine restored from an image of its running state
  has the identity of the original and must not run beside it or after it.

While the arbiter cannot be reached nobody gains a term. A machine that is alone serves on, and a
pair serves on as long as the standby acknowledges. If one of a pair is lost then, the other waits:
a primary keeps back the frames that were not acknowledged and a standby does not serve. Nothing
false is sent, and the service resumes when the arbiter answers. A term granted to a machine that
stops before it learns of the grant, or that was alone, has no successor. Its world is lost, and only
an empty arbiter starts another.

**On the wire.** `takeover::wire` has the fixed forms. A request to the arbiter and its answer are one
datagram of 32 bytes each. The link between two machines carries framed messages of at most
`MESSAGE_BYTES`: `Hello`, `Alive`, `Snapshot`, `Log`, `Acknowledgement`, `Pairing` and `Digest`. All
but `Hello` name their term. A decoder accepts exactly what an encoder writes. The forms carry no
secret and no signature, and a log holds the world's key, so the machines and the arbiter need a
network of their own.

#### The program both machines run

`witness/ring3` builds `bedrock-takeover` from `src/takeover_service.rs`. Every machine runs it, and
together they keep one recorded world, the TCP server of `durable_server.rs`, through the loss of
either. One program in the root world does the work and starts the rest: the card's driver in a
fenced world, as `bedrock-network` does, the recorded world, and for each report a program that ends
with it. The driver has two receivers. One is the service's address, 10.77.0.2, whose frames go to
the recorded world. The other is the machine's own address, made of the first two bytes of its
identity, where `net-core` runs the arbiter's datagrams and the link, one TCP connection to port
7100 of the holder.

**One copy.** Every machine that holds the world, live or not, holds the same two things. The base is
a snapshot and where its `Start` lies in the whole log. The kept log (`takeover_history.rs`) is every
byte from there on, 8 MiB at most, in the program's own memory. A holder moves each new byte of the
kernel's log there and gives the kernel the room back at once. A standby puts what it receives there.
A joiner, a standby that starts its replay late and the check at the end all begin from these two.
All records pass the decoder of `native_abi::replay` as they come in, so the program knows where each
whole one ends.

**A frame out.** The program takes a frame from the world, then reads the log's position, copies the
log up to there and queues the frame with that position. A frame leaves the queue for the card only
when `Member::release` allows its position. The ARP announcement of a new holder takes the same way.
The queue has 64 places, and a frame that finds none is lost as on a wire.

**Checkpoints.** Once the kept log is 1 MiB long the holder leaves arriving frames on the driver's
ring and sends the server an empty message. The server answers with an empty message and goes to a
checkpoint. The holder freezes the world, copies the log's end, where the `Start` will lie, takes a
snapshot and lets the world go on. If there is a standby, it gets the snapshot as an increment over
the base, in parts that go out only while no log byte waits, and answers with its digest. Then the
snapshot is the new base on both, and the log before it is dropped. A holder without a standby does so
as soon as the world has sent something again, so for it the world's last checkpoint does not become
the base and the replay at the end runs from an earlier one. A standby adopts every snapshot it is
sent, the last one too. If it then takes over, its replay has no later checkpoint to reach and
answers with the base's own digest once it has read the log to its end.

**Room.** Between its last frame in and the checkpoint a world can log no more than about 100 KiB: the
at most 16 frames its channel holds, the empty message, and after each of them one window of answers.
The kept log takes 1 MiB before a checkpoint is asked for. Frames also stay on the ring while less
than 1 MiB of it is free, whatever a standby does. The kernel's log object has 4 MiB, and a world that
fills it waits.

**A standby.** It is drawn at each joining whether a standby replays the log as it receives it or only
keeps it. The first asks for less time at a takeover and checks each checkpoint twice, by its own
replay and by the snapshot it was sent. The holder sends its base and the kept log, and pairs when the
joiner has the base with the same digest and lacks at most 64 KiB. After that message the joiner says
again what it holds. A link that breaks is not opened again in that term. A machine that joined but
does not follow yet then begins again with a new identity and the same address.

**A wrong copy.** Each part of a snapshot names the digest the holder found. A standby that finds
another drops the snapshot before it relies on it, so the base and the log it already had stay
right, and answers with what it found. The holder compares every such answer with its own digest. If
they differ, it ends the link and claims at once, since its world is the one the clients saw. A
joiner whose first snapshot was wrong begins again. A standby whose replay and snapshot differ, or
whose replay leaves the log, drops its copy and begins again with a new identity. One that has
claimed cannot, because the next term may already be granted to the identity it has. It reports that
and stops, and the service stops with it if the term is its own.

**Suspicion.** The holder and a standby that follows each say something at least every 200 ms. A
standby claims after 2 seconds without a word. A primary claims after 3 seconds, or when a frame has
waited that long for its acknowledgement, so of two that lost only the link the standby asks first.
Each looks at the link before it judges. A joiner is silent while it imports, so it has 30 seconds,
and each part of a snapshot that its stack acknowledges counts as a word. Nothing else waits for it:
the holder drops a joiner that keeps the world at a checkpoint or lets the kept log grow to 6 MiB,
and one that was silent for 3 seconds when another comes. On its own grant a standby cuts its kept
log to what it told the primary it holds, takes its replay to the end of that, calls `LogTakeOver`,
announces the address and serves alone. The lost holder may have asked for a checkpoint already, so
the new one looks each millisecond whether its world is parked until it had its first.

**The address.** A frame that an earlier holder sends late, or a lost announcement, can turn a switch
to the wrong machine. So a holder with a live world announces the service's address each second and
whenever a joiner connects, through the queue of withheld frames. One that claims does not, since it
may have lost its term.

**The end.** When the server has ended and no frame of it waits, its holder replays base and kept log
and reports the digest at the last checkpoint, which must be the one it reported before.

**The loop.** One thread does all of this and sleeps in one batch of requests: the driver's event, the
world's channel, its log and the nearest deadline. It does not sleep while a step late in the pass
has made an earlier one possible. It cancels what is left of the batch before it
does anything else, so nothing is pending on its ring while it works. Snapshots, digests, exports and
imports run in the same thread, because only the process that made a snapshot can use it. Frames wait
for them.

A message from the link that is malformed, of another term or out of order ends the link. Whatever
else a call refuses ends the program with a report that names the call, and the machine is then
silent. That includes `WorldImport` on a processor of another kind, which cannot be a standby for
this holder.

### The form of an extension

An extension is a small program that answers one question for the system, such as whether a request
for a right is refused. `libs/extension-form` defines its binary form, the checker that decides
whether it may run, and an assembler that builds it in a caller's array. The kernel runs programs of
the `RIGHTS` hook in ring 0, and the network driver runs those of the `INGRESS` hook in ring 3.

A program is a 20-byte header and at most 448 instructions of 8 bytes. The header holds the magic
`WZXF`, the version (1), the hook, the declared effects, the register count, the declared cost
(`u32`) and one type byte for each of 8 registers. An instruction is `op, a, b, c, imm: u32`, little
endian: `a` is the register written, `b` and `c` are the registers read. The decoder accepts each
instruction in one encoding only, so an unused field or reserved bit that is not zero refuses the
program. A register is a `Word` (`u64`) or a `Flag` (0 or 1) for the whole program.

| Instruction | Meaning | Cost |
|---|---|---:|
| `constant` | `a = imm` | 2 |
| `constant high` | `a = imm << 32` with the low half of `b` | 5 |
| `move` | `a = b` | 1 |
| `add`, `multiply` | wrapping | 2 |
| `subtract` | wrapping | 3 |
| `and`, `or`, `xor` | on three words or three flags | 2 |
| `shift left`, `shift right` | `b` by `c`; 0 when `c` is 64 or more | 7 |
| `equal`, `less` | the flag `b == c`, or `b < c` unsigned | 3 |
| `input` | `a` = word `imm` of the hook's context | 1 |
| `load` | `a` = `c` bytes (1, 2, 4 or 8) of the frame at `b + imm`, in network byte order | 17 |
| `if` | runs the first arm when the flag `b` is 1, else the second | 2 |
| `else` | starts the second arm; without it that arm is empty | 1 |
| `end if` | | 0 |
| `repeat` | runs its body `imm` times, 1 to 256 | 1 |
| `end repeat` | charged on each pass | 2 |
| `decide` | gives the word `b` as the verdict | 4 |
| `decide constant` | gives `imm` as the verdict | 2 |

`b + imm` does not wrap: a load that is not wholly inside the frame ends the program with the
hook's closed verdict. A verdict outside the hook's set counts as the closed one. The cost is the
most machine instructions the emitted code may execute for that instruction. Entry has a further 8
and exit, with the closed verdict, 10.

| Hook | Context words | Effects | Cost limit | Verdicts, closed first |
|---|---|---|---:|---|
| `RIGHTS` | site, object type, rights held, rights asked, 1 for another world's object | context | 256 | refuse, allow |
| `INGRESS` | frame length | context, frame | 4096 | drop, pass |

The checker (`checker.rs`) makes one forward pass with a stack of 8 blocks. The judgement is
`W |- s : W', c`. Under the program's register types and declared effects, block `s`, entered with
the registers `W` written, costs at most `c` and leaves `W'` written. `W'` is `done` when every path
through `s` gives the verdict. The meet of `done` and `X` is `X`; the meet of two sets is their
intersection. `cost(i)` is the table above.

- **Empty.** `W |- (nothing) : W, 0`.
- **Plain instruction.** `W |- i : W + a, cost(i)` if every register read is in `W`, every register
  has the type the table gives it, and the effect of `i` is declared. `input` has the effect context
  and needs `imm` below the hook's count of words. `load` has the effect frame.
- **Sequence.** `W |- s; i : W2, c1 + c2` if `W |- s : W1, c1`, `W1` is not `done` and
  `W1 |- i : W2, c2`. Nothing follows a verdict in its block.
- **Decide.** `W |- decide b : done, 4` if `b` is a word in `W`. `W |- decide constant : done, 2`.
- **If.** `W |- if b s1 else s2 end : W1 meet W2, 2 + max(c1 + 1, c2)` if `b` is a flag in `W`,
  `W |- s1 : W1, c1` and `W |- s2 : W2, c2`. Without `else` the cost is `2 + c1` and `W2` is `W`.
- **Repeat.** `W |- repeat n s end : W1, 1 + n * (c + 2)` if `W |- s : W1, c` and `W1` is not `done`.
  The body runs at least once, so what it writes stays written. A later pass starts with more
  written than the first, so checking the first is enough.
- **Program.** A program is accepted if `{} |- s : done, c`, `c + 18` is at most the declared cost,
  the declared cost is at most the hook's limit, the declared effects are among the hook's, its
  hook is the one the caller asked for, and blocks nest at most 8 deep.

Every sum and product is checked in 32 bits, and one that overflows refuses the program. An empty
arm or body is allowed. No rule yields an address, a store, a jump or a call.

`Checked` borrows the bytes it accepted and has private fields, and `check` is the only function
that makes one. It decodes instructions on demand. `if` and `repeat` have different ends, so an
emitter that keeps its own stack of open blocks meets each end with its matching block on top. The
assembler infers the effects and the exact cost and runs the same rules before it writes the header,
so a program it finishes is one the checker accepts.

### The machine code of an extension

`libs/extension-code` turns a `Checked` program into x86-64 machine code. `emit` writes it to the
front of a caller's array in one forward pass, does no optimization and returns the length. The code
is position independent and is entered at its first byte as
`extern "sysv64" fn(context: *const u64, frame: *const u8, frame_length: u64) -> u64`. No program
gives more than `MAX_CODE_BYTES`, and an array too small for the code is refused.

| Register | Holds |
|---|---|
| `r8` to `r15` | registers 0 to 7 of the form |
| `rdi`, `rsi`, `rdx` | the context, the frame and its length; nothing writes them |
| `rax`, `rcx` | values inside one instruction of the form; `rax` returns the verdict |
| `rsp` | 8 counters, one for each nesting depth, and one word that aligns the stack |

The entry saves `r12` to `r15`, reserves 72 bytes and jumps over the two exits to the body. One exit
loads the hook's closed verdict and falls into the other, which restores the registers and returns.
The code uses 112 bytes of stack, its return address included, and never writes below `rsp`. It
leaves `rbx`, `rbp`, the direction flag and the vector and x87 state alone. The kernel does not
enable indirect branch tracking, so there is no `endbr64` at the entry.

Every branch is direct with a 32-bit displacement. Branches to an exit and the end of a repeat go
back to a known place. A forward branch waits in a stack of open blocks that mirrors the form's,
and is patched once, when its block closes. A repeat counts down in the stack word of its depth,
which no instruction of the form can name.

A load adds the offset to the base and leaves through the closed exit on a carry. It then compares
the sum with the frame's length, and the end of the read with the length, and leaves when either is
outside. After each comparison it masks the offset with that comparison's carry. The processor may
run past a mispredicted branch, but the offset it then uses is inside the frame or is 0. No bound
comes from a subtraction, so a frame shorter than the read cannot wrap one. A shift by 64 or more
clears its result with the same kind of mask. `decide` compares the word with the hook's set and
takes the closed exit when it is outside.

`encoder.rs` has one function for each form of machine instruction, over a register type without
`rsp`. The emitter counts the machine instructions it writes for the entry, the exits and each
instruction of the form, and refuses the program when a count is over the cost in the table above.
The code of one instruction has no loop inside it, so that count bounds what it executes.

The author of a program must not choose bytes of ring 0 code. `emit` therefore takes a random word,
and writes every 32-bit value of the program as the value xor that word and an instruction that
undoes it. A trap follows every jump to an exit, the return and the last instruction, and fills the
rest of the array, so a processor that runs straight on past a jump finds no code there. No path
executes a trap, so none is counted. The array must be the whole mapping, or what else the mapping
holds must be traps too.

### An extension written in eBPF

`libs/ebpf-form` turns a subset of eBPF, the instruction set of RFC 9669, into a program of the form.
`translate` takes the eBPF bytes, the hook and a caller's array, and returns the length of the
program or an error that names an 8-byte slot. Nothing trusts it. What it writes passes the checker
like any other program, in the kernel's door or the driver's, so a wrong translation can give a
wrong verdict but no code that breaks the form. It verifies nothing about the eBPF beyond what the
translation needs.

An eBPF register that holds a number is a word of the form. The translator keeps what each register
holds on the path it follows: nothing, the context pointer, a number or a known constant. In the
table `s` is a scratch word, and `imm` is sign extended to 64 bits, or taken as 32 bits by an
instruction of 32 bits.

| eBPF | In the form |
|---|---|
| `ADD`, `SUB`, `MUL`, `OR`, `AND`, `XOR` | the same operation; an `imm` is put in `s` first |
| `LSH`, `RSH` | the count modulo 64, or 32 for the 32-bit form, in `s`, then the shift |
| `NEG` | 0 less the register |
| any of these in 32 bits | the same, then `and` with 2^32 - 1; `RSH` clears the high half of its operand first |
| `MOV`, `LD_IMM64` of a number | `move` or `constant`; a 32-bit `MOV` clears the high half |
| `MOV` of the context pointer | nothing; the translator notes the copy |
| `JA`, in both encodings | nothing; the translation goes on at the target |
| `JEQ`, `JNE`, `JGT`, `JGE`, `JLT`, `JLE` | `equal` or `less`, then `if` |
| `JSET` | `equal` of the register and the register less the shared bits, then `if` |
| a jump that compares 32 bits | the same on copies with a clear high half |
| `LDX DW` from the context at `8 * word` | `input`, for `RIGHTS` |
| `LD_ABS`, `LD_IND` of 1, 2 or 4 bytes | `load` into r0, for `INGRESS` |
| `EXIT` | `decide` |

The packet loads are the legacy ones that socket filters use. They read network byte order and end
the program with 0 when they leave the frame, which is what `load` does for `INGRESS`. As the Linux
kernel documentation says, they need the context pointer in r6 and lose r1 to r5, so a later read of
one of those is refused. The offset of `LD_IND` is the signed 32-bit sum of the register and `imm`.
A negative sum lies outside the frame; Linux gives some of them a second meaning, an offset from the
network or link header, which is not offered. Offset 0 is the first byte of the Ethernet header.

At its start r1 holds the context pointer and no other register holds anything. The pointer is not a
number: it may be copied and may be the base of a context load, and any other use is refused. For
`RIGHTS` r0 is the verdict of the hook. For `INGRESS` a filter passes a frame when the low 32 bits of
r0 are not all zero, as a socket filter does. A socket filter's answer is also the number of bytes to
keep. Here the whole frame passes.

The form has blocks and no jumps. Every accepted jump goes forward, so each path ends in an `EXIT`. At a
branch one side goes inside an `if`, and because it always gives the verdict, the other side follows
the end of the block without nesting. What the sides share is translated once for each. Each copy
therefore has one path that reaches it, and a register that only another path wrote holds nothing in
it. A pass from the last slot to the first (`nesting.rs`) finds how many blocks each instruction needs
when the shallower side goes inside. The translation then follows one path at a time and keeps the other
sides in an array of 8, so nothing recurses.

| Limit | Value |
|---|---|
| eBPF slots | 448 |
| Instructions of the form, copies included | 448 |
| Instructions followed, copies included | 1792 |
| Nested blocks | 8, so two sides that need the same number need one more |
| Registers of the form | 8: one for each eBPF register that ever holds a number, a flag if there is a branch, and up to two scratch words |

The first scratch word serves constants, masks and shift counts, and the second a comparison of 32 bits.
So a program that branches and compares 64 bits can keep numbers in 6 registers. The cost limit of the
hook applies as to any program.

All else is refused: the stack and r10, stores, maps, calls, tail calls, backward jumps, signed
comparisons, division, modulo, arithmetic right shifts, sign extension, byte swaps, atomic operations,
and the direct packet pointers of XDP. Byte swaps have no use here, since the packet loads already give
the order of the processor. An instruction with an unused field that is not zero is refused, also where
no path reaches it. Two rules of the Linux verifier do not apply: unreachable instructions are allowed,
and a constant shift count above the width is taken modulo the width.

### Loading an extension

`wost::arch::current::extension` is the only way from bytes a program supplied to code that ring 0
runs. It takes the bytes of a program and never machine code. `Draft::rights` runs the checker and
the emitter, `Draft::seal` writes the code to sealed frames, `AddressSpace::map_code` maps them and
`Code::decide_rights` enters them. Each step takes the value the step before it returned, and
nothing else makes one, so no caller can have ring 0 run a byte the emitter did not write.

`emit` writes into 8 pages of the kernel's heap, which never execute and go back when the load
ends. No world pays for those pages, so a world has one load at a time and another answers `BUSY`.
The code then takes the whole pages it needs, 1 to 8, as arena data frames of the loader's
world. They are written with the traps that fill the last page, then sealed. That flush also makes
every other processor execute a serializing instruction before the code can run.

The code window gives each arena node 8 places of 16 pages. The code starts at the first page of its
place, and at least 8 pages after it stay unmapped. The place follows from the arena, so one world
cannot use up another's. The leaves are present and nothing else: not writable, not for ring 3, not
global and not owned. The window is in the kernel half, so every full root has it. The stripped roots
do not. Its page tables are kernel frames made on first use, at most 513 of them, and are kept. No
other mapping or unmapping call accepts an address in the window. The addresses are not random,
because the image has a fixed address too. The random word of each load is what hides the bytes.

`Code::decide_rights` borrows the code while it runs, so when a `Code` drops no processor is inside.
Its drop clears the leaves, waits for the kernel flush, gives up the place and then releases the
frames to their arena. It needs interrupts on and no spin lock held, as every release of a sealed
frame does. Running needs neither: the code takes no lock, has a bounded length and may be
interrupted or preempted at any instruction. The call is an ordinary indirect call. Enhanced IBRS
and the IBPB at a change of user root cover it, as they cover the kernel's others.

`ExtensionLoad` (`kernel/src/queue/extension.rs`, `kernel/src/extension.rs`) copies the program out
of buffer 0 once, draws the random word from the kernel's generator, which gives it to nobody, and
charges the pages to the code quota that `handle` names. `MODIFY` on a quota makes code for ring 3,
and `WRITE` beside it code for ring 0. Only the root's handle is made with `WRITE`, so a world that
was granted code pages cannot bring code into the kernel. An extension is an object of the loader's
world with one handle, and it never enters another world. Its last reference releases the code first
and credits the quota after that. A snapshot refuses a world in which a handle names one.

### The rights policy of a world

`ExtensionAttach` makes an extension the rights policy of a world. The kernel then runs it at each
derivation of a handle in that world, and a refusal makes the operation answer `DENIED`. It can
refuse what the kernel would allow. It cannot allow what the kernel refuses, or change the rights
asked for.

A handle table takes rights only as a `policy::Allowed` (`kernel/src/policy.rs`), whose field is
private. `policy::derive` asks the policy and makes one. `Allowed::minted` makes one for a new object
that came from no handle and no message. `Allowed::admitted` makes one for a handle whose receiving
world was asked when it entered an inbox or a reply. So code that adds a handle must ask, or name one
of the two reasons not to. These are the sites (`native_abi::policy::site`):

| Site | Asked | Of which world |
|---|---|---|
| `DUPLICATE` (0) | in `Duplicate`, before the copy | the caller's |
| `SEND` (1) | for each handle that a message, a call or a reply takes out of a table | the sender's |
| `RECEIVE` (2) | for each handle that enters an inbox or the stage of a reply, and again when a re-homed inbox carries it into another world | the one it enters |
| `REPLY` (3) | for the reply right of a call, before the call commits and again when the read installs it | the receiver's |
| `SPAWN` (4) | for the staged space and the bootstrap endpoint a spawn takes, then for that endpoint in the new process | the spawner's, then the new process's |
| `OPEN` (5) | for what `OpenAt` found, and in `ImageOpen` before the lookup | the caller's |
| `SEAL` (6) | in `MemorySeal`, before anything is charged or sealed | the caller's |

The policy reads five words: the site, the object type (`native_abi::policy::object`), the rights of
the source, the rights asked for, and whether the object belongs to another world. At `RECEIVE` the
source is the message, so the two rights are equal. An object of no one world, such as a file or a
network queue, is never foreign.

A refused send or reply puts every handle back, and a refused reply keeps its right. A call whose
reply right is refused never commits. A re-homed handle that is refused arrives dead, like one that
may not enter the world. A call that a re-home carried into a world that refuses the reply right is
abandoned at its read, and the reader gets the message with no right.

These make a new object for the caller and ask nothing: `ChannelCreate`, `MemoryCreate`,
`SpaceCreate`, `WorldCreate`, `GuestCreate`, `ExtensionLoad`, `EventOpen` and the process handle of a
spawn. So do operations of the root alone, which never has a policy: snapshots, clones, records,
stored worlds and network queues. `Map` and `BufferRegister` make no handle.

The policy is a plain field of the world's record. It is written only while nothing else holds the
record, so a derivation reads it without a lock. A world takes one policy at most, before its first
spawn begins, and keeps it until it is gone. A new world shares its parent's policy before anyone
can name it, so a world with a policy has no descendant without it. A snapshot refuses such a world,
because a clone is a child of the root and would have none.

A derivation can run under the table's lock or under the pin of the receiving world, with interrupts
off. The code takes no lock and runs at most 256 instructions. A message asks about at most 16
handles for each world, and a re-home about at most 32.

The code stays in the world that loaded it, charged to the quota named there, and the loader may close
its handle. Each world with the policy holds one counted reference and one borrow of the extension
(`extension::Policy`), which is the only way to run one. It gives up the borrow first, so the last
reference never meets one. A world gives up its policy before it leaves its ancestors, one of which
is the loader, and a world closes only after its descendants leave. A creation that unwinds gives it
up later, but its thread runs in a descendant of the loader, which cannot close before that thread
is done. So the code outlives every world that runs it.

### The door to a packet filter

`IngressFilter` in `witness/rt` (`ingress.rs`) lets a program in ring 3 run code it made, and only
code this emitter wrote. `load` checks the bytes for the `INGRESS` hook and emits them into one page.
A program whose code is longer is refused. It writes the page through a mapping at the end of the
shared window, unmaps that, seals the object for execution with the caller's code quota, maps it for
execution in its slot and closes the handle. It then reads the page back and compares it with what
it emitted. The answer therefore does not depend on the completions of a ring that another thread
might also use.

The 256 slots lie just above the shared window, where only sealed pages are ever mapped. No code is
unmapped before the program ends. `Ring::submit` refuses a `Map`, `Unmap`, `Reserve` or
`ThreadCreate` that names one of those addresses in the caller's own space, after it has decoded the
submission as the kernel will.

`passes` takes the frame as a slice and answers whether the verdict was to pass. A frame of 8 bytes
or fewer is copied to 8 zeroed bytes first, since a load past a mispredicted branch may touch 8
bytes from the start.

### Entry block and time page

A program starts at its ELF entry with `RSP` 16-byte aligned on a 64-byte entry block: version
(`u64` at 0, value `4`), the launcher's argument (`u64` at 8), the bootstrap handle (`u64` at 16),
the launcher's operand (`u64` at 24), the addresses of its ring (32), buffer 0 (40) and time page
(48), and a zero `u64` at 56. The argument is also in `rdi`; every other general register is zero.

The kernel places the stack, ring, buffer 0 and time page of each process at addresses drawn from
a placement seed the space stores, derived once from the world key (`kernel/src/space.rs`). Each
is sampled up to eight times from the seed and a stored counter above 4 GiB and below the user
end, then placed first fit, with no overlap; the stack keeps one unmapped page below it. No fixed
user address remains in the ABI.

Each placement and each `Map` is a mapping record of the space, at most 64
(`limits::SPACE_RECORDS`), and every user leaf the kernel writes for a memory object is the image of
one. A leaf names its arena data frame by reference: the frame's token counts its readable and
writable leaves, refuses to seal while a writable one remains and to be freed while any remains, and
once mapped waits for every other processor to pass the newest shootdown before it seals or frees.
A mapping of another world's shareable object holds no reference to it. Under the space, `Map`
claims one of the object's mapper slots for the mapping process, maps the pages from the
caller's own table earmark, then commits the slot; `Unmap` and a process teardown clear the leaves,
wait for the flush and free the slot. A `Map` holds the object only while its last reference
remains, so a mapper never keeps a condemned object from ending. The object's owner revokes: when
the object's last reference goes while a slot is claimed, or while another world holds the object
for an operation, the object joins its world's chain of doomed objects, and the reaper, with at most
one collection of each world's chain queued, closes it to new claims and revokes each slot. A
revocation takes the mapping process's space when it is in the process and withdraws the mapping
itself; when an operation has the space out it marks the process, under the same lock as the space,
and that operation, or the process teardown clearing the space, takes down every record whose slot
is being revoked, waits for each flush and frees each slot before it puts the space back. A mapper
that takes its own mapping down, by `Unmap`, its teardown or a map that finds its slot revoked and
answers `DEAD`, frees a revoked slot too. The owner releases the frames only once every slot is free
again. A dying world revokes every mapping of its objects in other worlds as it stops its threads,
and its processes release their tables only once that is done, so the mappings are gone before its
endpoints close toward their peers; once no other world can take a reference it ends every object it
still has, those in transit included (`kernel/src/memory.rs`, `kernel/src/space.rs`,
`kernel/src/process.rs`). Registered buffers, `MemoryCopy` and `MemorySeal` take only objects of the
caller's world.

The loader writes each segment of the image into its own sealable object, seals it read-only or
executable against the world's code quota (65536 pages for the root), then maps it by record; the
stack is a writable object. A refused spawn and a process teardown clear the records, wait for that
flush, release each record's references and then reclaim the tables. The ring, buffer 0 and time
page are arena data frames the kernel also reads through a shared view (`mm::SharedRing`,
`mm::SharedBytes`). Each has a shared record, and `Space::share` maps it by `map_frame` and keeps a
`SharedFrame` reference to it, so the frame outlives every leaf naming it whatever order the queue
and the space go in; `clear` drops those references only after its flush. The holder count and the
frame's token live in an arena object frame of the same world, so sharing takes nothing from the
kernel heap. Each world's time page is a frame of that world, made when the world is prepared.

A user space's roots and tables are arena `Table` frames of its world, named only by their links:
the space keeps their count and its arena, and rebuilds each token from the tree, checked against
the frame table, when `reclaim` returns them or a dropped space surrenders them. `Unmap` unlinks
every table under the range that no entry uses, in the flush that clears the leaves, chains the
unlinked tables through their first entry (never present), and returns them after that flush. The
entry enclave is checked by walking the tables again, not by building lists, so building a user
space takes no kernel heap either.

The time page is mapped read-only at its placed address (`kernel/src/timepage.rs`, layout and field
widths in `native_abi::timepage`, whose `Constants::encode` writes the constants). Version 3 holds
constants written before any mapping exists: version (`u32` at 0, value `3`), page size (`u32` at
4), mode (`u32` at 8: `0` none, `1` normal, `2` recorded), precision in nanoseconds (`u64` at 16) and generation
(`u64` at 24, initially 1, set to the clone identity before any restored mapping).
One aligned `u64` at 64 holds world time in nanoseconds. Only a world with
the raw time right can execute `rdtsc`, so the page carries a value, not a conversion, and needs no
sequence lock. A raw world's page is the same.

World time belongs to a world's clock, a `timepage::WorldClock` in the world's registry entry: host
time minus the world's origin, the host time at which the world started rounded down to its
precision, so it starts at 0 and never reveals host uptime. The clock holds the origin as a signed
count of precision steps (`world_tree::Epoch`), because a captured time is rounded up and so can
exceed the time since boot when the precision is coarse. Verus checks that a restored clock reads exactly the captured time, never
less afterwards, and that a deadline is the first host time at which the world reaches it. A world's precision is fixed when it is
made: 1 ms for the root, and for a child its parent's or a coarser one its creator asks for. Every
precision is the root's times a power of two (`timepage::is_ladder_precision`); `world::create`
refuses any other value, or a finer one, with `LIMIT` before it changes anything. Since every origin
is a multiple of its precision, all grids share host time 0 and of any two one refines the other, so
worlds that compare readings resolve nothing finer than the finest precision among them. The
clock rounds world time down to this precision. If the page already covers the reading, the
clock returns its published value without taking the page lock. Otherwise it raises the page
word by a compare-and-swap maximum in `wost` and publishes the result before releasing the lock.
`Uptime` serves the same values.
World time from ring 3 reaches the host clock only through `WorldClock::to_host_ns`, which rounds up
to the precision and keeps `u64::MAX`, so every `Timer` and `ChannelCall` deadline lands on the
world's grid. A queue and a thread name their world by node and generation and resolve the clock
through `registry::clock` at each use, which reads the registry entry and takes no lock.
On first entry and every return to ring 3, `thread::prepare_user_return` resolves the owner
once, retires the thread if its world or process is dying, and otherwise refreshes the page.
While a program's thread runs the scheduler arms its
alarm at least every max(precision, 1 ms), so a program spinning in ring 3 sees time advance. The
cost is one timer interrupt per millisecond on a processor running such a thread, and none while no
program's thread runs. Spawn takes the target world's clock (`registry::clock`) and maps that
world's page.

A recorded world's clock moves only in `WorldClock::advance`, once when a call is admitted and once
after each wait, and each move is logged. In a replay `WorldClock::serve` moves it at the same points
to the logged value. `now_ns` returns the value last served, a deadline has
passed exactly when that value reaches it (`decision_ns`), and the refresh alarm, which still bounds
how long a killed program can run on, leaves the page alone. A program that spins on such a page
would wait for ever, so the mode word says `recorded` and the program must enter the kernel to see
time pass.

## 7. Processes and the loader

`user::spawn` (`kernel/src/user/construction.rs`) refuses unless every ring 3 precondition holds, in
this order: interrupts admitted, the boot thread on a guarded stack, NX on, `CR4.TSD` set on the
boot processor before any thread ran (recorded once, never the spawning thread's live `CR4`),
extended state isolated, the clock calibrated, the random generator seeded, the service worker
running, and a shared or paired isolation mode. It then builds the address space, loads the image,
maps a one-page user stack at `0x0000300000000000`, maps the time page, the ring and buffer 0,
creates the handle table with its birth handle, binds the space with its world's counter access and
publishes a thread. The shipped boot spawns into the root world; `user::spawn_in` names a target
world and optionally a birth endpoint the caller holds, which it consumes, re-homing it into the
target when it lives elsewhere. Every object of the process but its observation is built in and
charged to the target world's arena, and its handle mixer and placements derive from that world's
key. Before it builds anything it earmarks, in that arena, every frame its queue, table and birth
endpoint can need, so a full arena refuses the spawn with nothing changed in any world but the given
endpoint released. A spawn counts itself into the target world under its life lock, only while the
world is Live, so a dying world refuses it with `NoWorld` and the teardown's `Quiesce` waits until a
spawn in flight has finished or unwound. That wait covers at most the spawns in flight, and a
spawn's build reads its image from memory and waits only on TLB flushes, so it is bounded. Before it
binds the space the spawn reads the world again and unwinds if it is no longer Live, and the one
refusal after the binding, a thread that cannot start, releases it. Killing the world tears the
process down through the world teardown. `ProcessConstruction` owns the space and every mapped range
until the thread is published, so any refusal rolls back through one owner.

A process is an object in its world's process pool (`kernel/src/process.rs`). It holds its
launch values, its table and ring (`TableRef`, `QueueRef`), its address space once its first thread
is bound, the weak name of its observation and a count of its threads. Each thread names it as its
owner. There is no parent and no fork; the kernel spawns one program at boot. How a program ended is
kept in the process when the thread that ended it retires: `Exit` stores its status, and a fault
stores the vector, error code, `CR2` (for a page fault, read before interrupts reopen; zero
otherwise) and `RIP`. Either one wakes the process's waiting threads, a thread that registers a
wait afterwards ends it at once, and each thread of an ending process retires on its way back to
ring 3, a created thread before it first enters ring 3. The process state machine
(`libs/world-tree`) takes Running to Exited once, then to Released.

`ThreadCreate` starts another thread of the calling process (`Process::spawn_thread`). The
thread's record and kernel stack are charged to the world's arena, and the thread to the threads
limit the world kept after its children's shares: every thread record debits it when made and
credits it when released, kernel threads in the root world included. Each thread holds its own
binding of the process's space in its record, and the space counts the bindings it handed out
(`AddressSpace::bind` and `unbind` in `wost`); it reclaims its tables only once every one came back.
The space leaves the process for one operation at a time (`Process::with_space`), so a `Map`,
`Unmap` or `ThreadCreate` while another operation has it answers `BUSY`. An operation takes down
every mapping revoked while it had the space before it puts the space back.

A program spawns a process with `ProcessSpawn` (`kernel/src/queue/process.rs`,
`kernel/src/process/spawn.rs`). It first builds a staged space in its own world: `SpaceCreate`
makes an empty space and a handle with `TRANSFER MAP` (`kernel/src/space/staged.rs`). `Reserve`
records a seeded or fixed range, and `Map` and `Unmap` name the space by that handle.
An executable `Map` lands only inside a `Reserved` record, carving it,
and a staged space refuses another world's object. The spawn descriptor (`native_abi::spawn`)
names the target world (the caller's own or a descendant, with `SPAWN`), the staged space, the
entry, the stack top, the argument, the operand and a bootstrap endpoint. The space and endpoint
handles leave the caller's table as one move while the spawn runs and come back on any refusal.
The entry must lie in an executable record of a sealed executable object, and the 64 bytes under
the 16-byte aligned stack top in one writable object record, where the entry block goes. Into the
caller's own world the staged space itself becomes the process's. A descendant spawn copies each
ordinary mapped object into that world in the state the spawn's plan saw (an original sealed
after the plan gives a writable copy), with each executable copy charged first to the quota its
original was charged to, and rebuilds every record at its address.

The loader retains one executable segment by its full descriptor within the
same image. Each descendant gets a local object and its own execute charge.
When the ancestor owns the sealed frames and all their colours are admitted,
the local object holds a counted source reference through its last unmap and
flush. It grants no handle into the ancestor. The seal publishes the colour
mask only after every frame has finished sealing.

The image loader keeps one sealed initializer for the first file-backed writable page and uses
it in successive descendant launches. A private template requires a descendant. The child's
private mapping starts with a read-only leaf over that source. A colour mismatch or an ordinary
alias in the staged space makes the private copy at launch. The child names the source by
generation and releases it after replacing or unmapping the leaf and draining stale translations.
Ancestor teardown waits for descendants to detach before draining memory-object references.
A user write-protection fault on the shared page copies it into the prepaid child frame under the
process's exclusive space operation. It first replaces the leaf
read-only and waits for shootdown, then grants write access and waits again before returning to the
faulting instruction. Concurrent faults recheck when the space is available.

The kernel then maps the ring, buffer 0 and time page, builds the table, ring, process and an
observation in the caller's world, and creates the thread. Before building any of these or copying
the space, the kernel reserves the thread debit, frames and an unmapped stack slot. Early refusal returns
the whole reservation. Only once the thread exists does the endpoint move
into the new table's first entry with exactly the rights the caller held, re-homed when the world
differs, and the space go to the
process, so a thread that cannot start leaves both where they were. The caller receives a process
handle with `DUPLICATE TRANSFER WAIT INSPECT`; a staged space and a process handle never leave
their world. A staged space whose last handle goes while it still holds records is cleared by the
reaper, and a dying world clears all of its staged spaces at `ClearSpaces`.

`Wait` on a process handle answers with the ending's detail and kind (`native_abi::wait`): exited
with its status, faulted with its vector, or killed. It answers at once for a process that has
ended; otherwise it registers in one of `limits::OBSERVERS` (4) slots of the observation under the
lock its status is written under, and the teardown's P0 answers every registered wait once its pin
is released. By then every thread slot the process occupied has returned to its world. The
world may spend those slots again before the observer runs. Table and address-space cleanup
can still be pending. A pending wait holds its own reference to the observation, so closing the last
process handle leaves it registered; the one path that settles it (the answer, a cancel or the
ring's abandon) gives back its slot and that reference.

`MemorySeal` with flag bit 1 seals for execution against the code quota its `second` handle names
(`MODIFY`). A code quota handle names a world's quota weakly and enters only that world or an
ancestor, and only that world can seal against it. The root starts with 65536 pages. Every other
world's quota is what `WorldCreate` took from its parent's, and none unless the parent named its own
quota there. The pages stay charged to the parent for the child's life. They go back when the creation
fails or when the child leaves its parent's set, by which time every object charged to the child's
quota has ended. A clone gets no quota of its own: the kernel charges its executable copies to the
root, as it does those of the snapshot, and a world that still holds a quota handle cannot be
captured. `process::spawn_loader` (`kernel/src/process/loader.rs`) starts the loader in the root
world: it copies the loader module into an object sealed for execution, mapped whole at
`address::LOADER` and entered at its first byte, gives it a stack, and posts one bootstrap message
(`native_abi::bootstrap`) into an endpoint with no peer. Each image role carries a sealed
read-only handle, an exact byte count and a filename. The message also carries the root world
without `KILL`, the root's code quota, the FAT root directory if mounted, and the available
console and keyboard handles. When the boot recovered a panic, role 10 (`CRASH_LOG`) carries a
sealed read-only object that holds a byte count, the panic and its trace records, one to a line. The
loader passes it to the supervisor, which prints it to its console and closes it. Role 11 (`TRACE`)
carries the trace with `TRANSFER READ`. The box manager leaves both unread.

The observation (`kernel/src/process/observation.rs`) is an object in the spawner's world, the root
for a kernel spawn, paid from the spawner's arena. The spawner holds it strongly and the process
names it only weakly, so the spawned world can die while the spawner still reads it. The teardown
takes a strong reference of its own for each write, so whichever of it and the spawner lets go last
removes the observation. The status lands there once: an exit becomes `Exited(status)`, a fault
`Faulted(vector)`, and an end with no recorded reason `Killed`. A second write is refused.

The boot programs (`witness/ring3/src/boot_program.rs`, over `libs/elf64`) read the first page of
`witness.elf` and use the module's exact byte count to bound segment copies. They stage static ELF
at its linked addresses, reject overlaps and writable executable segments, and require the entry to
lie in an executable segment. Each child starts on a guarded stack. The in-kernel ELF loader builds
isolated self-test fixtures only.

The flat loader starts the supervisor from `witness.elf` in the root world. It transfers the image
and code quota through the supervisor's bootstrap endpoint and waits for its result. The supervisor
creates child worlds and sends a staged stack larger than one world's entire frame reservation.
It requires `ProcessSpawn` to return `NO_MEMORY` and `WorldInspect` to report unchanged counts for
that world and its sibling. It then observes a successful echo in the sibling and an invalid-opcode
fault in a separate world. For the channel handoff, one child queues traffic in both directions
and transfers both endpoints through the supervisor. The supervisor removes the source world and
passes the live endpoints to a successor, which reads the queued traffic in order and sends a new
message over the same pair. Every child world is killed and its handle closed before the
supervisor reports agreement.

The supervisor gives the trace to an exporter (`witness/ring3/src/trace.rs`), a process of the root
world that holds only that handle and a duplicate of the console's. The exporter drains every
processor's ring three times, 10 ms apart, and prints for each the records read, the records lost and
the newest four records. Printing them all would fill the trace again. It fails if a record names
another processor, goes back in time or is malformed, or if a round shows no `RingEnter` call.

The loader hands the supervisor the boot directory with rights to enumerate it and to open what it
holds. The supervisor enumerates the directory when it is mounted. It starts a ring 3 terminal with
console and keyboard handles and passes along the directory with enumeration rights. The terminal
edits a line of text and accepts `help` and `ls`. It lists the mounted FAT root on demand through
the directory handle.

`witness.elf` is the ring 3 witness, the Rust program `witness/ring3` over the runtime
`witness/rt`, which alone outside `wost` may write `unsafe`. Its entry block argument picks a
behaviour: an `Echo` or a `Duplicate` through the ring, an unserved call, a fault, a jump into the
kernel half, a direct counter read, an invalid return stack or flags, a read of the kernel-half
address in the entry block's operand, `RingWait` idle and after a `Timer`, `ThreadBase` with a user
base and with refused ones, `syscall`, which faults with `#UD` because `EFER.SCE` is clear, or
VMware's backdoor `in` on port `0x5658`, which must fault with `#GP` and its magic still in `rax`.
The selectors, the unserved call number `0x0BAD_0BAD` and the agreement status are
`native_abi::witness`, named by the witness, the self-tests and the gate. Self-tests in
`kernel/src/selftest/processes.rs` attribute each ending to its program. It checks
the entry block
and ring versions, and it reports by how it ends: exit status 0 is agreement, a nonzero status
names the first wrong answer, and a behaviour built to fault ends in that fault. It is a boundary
check, not a userland. The runtime sets `AC` only across `int 0x80`, so no program access runs
under alignment checking. Its `Entry` is built only by the unsafe `Entry::read` of the entry block,
so a ring view always names the kernel's ring, and `_start` and the start function it calls are
unsafe. `call` refuses a user-half `ThreadBase`, which `set_thread_base` sets only to a
`&'static u64`, so `thread_word` reads only an immutable word.

`xtask` builds the loader and witness in release, in `target/witness`, with `-C code-model=small`
appended to the kernel target's flags and no LTO. It packs the read-only loader loads at `0x200000`
as a flat image. The witness links as a static `ET_EXEC` at `0x400000` through
`witness/ring3/link.ld`. Its text, read-only and writable loads are page aligned, and program
header 0 is the text load. `xtask/src/image/witness.rs` refuses an image with a dynamic section or
interpreter, an empty, misaligned or writable and executable load, more than 8 loads, or a load
past 2 GiB. The loader maps each witness segment at its `p_vaddr`. The
service worker logs `user: ring 3 call observed` once after the first call from CPL 3.

`copy_from_user` and `copy_to_user` (`wost/src/arch/x86_64/usercopy.rs`) are the only code that
opens the SMAP window, for one copy. Each first walks every page and requires effective `USER`
permission, checks the range against the user limit by comparison, and recovers a fault at a
linker fixup that only the trap adapter writes.

A dedicated reaper clears its wake flag before each round. One round takes
all work pending at its start. A submission during the round sets the flag for another pass.
The worker advances each teardown until it finishes or a step must wait. Only an idle
worker with unfinished cleanup arms a one-millisecond retry. New work can wake it sooner.
Every exiting thread joins the reaper's list (`kernel/src/reaper.rs`), which it
serves alongside the world teardowns, so no path running on that stack frees or reuses it. The
reaper waits until the thread is dead and `on_cpu` is clear, then gives the thread's binding back
to its process's space. It removes the thread record, credits the slot and releases the stack
before counting the thread out (`ProcessRef::depart`). A borrow delays removal without returning
the binding twice. Under the process life lock, `Exit`, a fault or the last thread's `ThreadExit`
can set the ending only once and only while the world is live. If the world is already dying
and no ending was recorded, the observer receives `Killed` even if a worker exited normally.
The reaper runs the teardown steps of `kernel/src/process/teardown.rs` in order. P0
fixes the status and writes it to the observation; P1 confirms every thread is counted out; P2 ends
every queued operation with `CANCELLED` and waits for a running one; P3, in a dying world only once
that world's objects are mapped in no other world, releases the registered buffers and returns the
table and ring to the world's pools, the table releasing every object its entries held; P4 clears and reclaims the address space; P5 releases the process and writes the
ending as an `exit` or `fault` boot record, once. A step that must wait rejoins the tail through
the surviving thread or process record. The reaper continues with the next entry.

## 8. DMA isolation and PCI

The kernel's first act, before memory initialization, is `iommu::secure_handoff`. Ordinary images
accept only the CPU-identified QEMU TCG or VMware platform. The opt-in VMX smoke image also accepts
the exact QEMU/KVM hypervisor leaf with the strict QEMU DMA fence. A device can rewrite RAM but
cannot forge the hypervisor CPUID leaf. The handoff requires a checksummed `WZDH` ACPI table,
which `xtask` supplies to each machine, attesting CF8/CFC reach, static requesters and quiescence
until this point. It then
clears and reads back Bus Master Enable on every function of segment 0; the walk owns the
configuration ports for its length instead of holding their lock, so no claim starts during it.
VMware's 440BX host bridge, whose BME bit is read-only, is kept as a qualified non-requester, and
its PIIX4 ISA bridge is fenced by masking both 8237 controllers. Any other refusal panics, so a
machine without CF8/CFC configuration access does not boot.

`iommu::discover` validates the DMAR. Before the first topology read, `survey_the_bus` takes over
every segment-zero VT-d unit with an empty root and an empty interrupt-remapping table. Takeover
needs whole-segment coverage proved statically by one `INCLUDE_PCI_ALL` unit or by the existing
single-unit platform `WZDM` attestation. Reserved regions and inherited translation, queued
invalidation or interrupt remapping refuse takeover. Translation stays enabled after takeover.
`kernel/src/iommu.rs` holds the policy and `wost/src/arch/x86_64/vtd.rs` operates the registers
over the encodings in `libs/vtd`.

`pci::snapshot_topology` seals every bus, device and function into one `PciTopology`. Bridges form
a single-parent tree with nested bus intervals. Bedrock resolves each PCI requester to the one
explicitly scoped DRHD or to the default unit. Every live requester must resolve before a device
can be admitted or interrupts enabled.

Each VT-d unit provides eight DMA domains. Requesters on the same unit and bus share a context
table. Each requester gets its own second-level tables and domain ID. A mapping binds its frames to a
non-repeating owner identity. A failed map, unmap or invalidation retains the affected frames.
Retirement checks the complete set of live mappings, clears the requester's context and drains
DMA before releasing those frames or reusing the domain ID. Within a live domain, unmap and
mapping rollback unlink empty second-level tables. The slots return to the arena after the drain
completes. Admission clears the root before publishing its context and each child table before
linking it. For noncoherent walks, each clear flushes the page's cache lines once. Other requesters
keep their contexts. Admission spends the function's `DmaDomain` proof and enables the upstream
bridges. A bridge lease lasts while a live domain on any unit depends on it.

A DMA loan and its foreign mapper slots change under one lock. A fresh loan first
excludes foreign mappings. Only after device setup can its named world generation claim
a mapper, even if another world holds a valid memory handle. Retirement blocks new claims.
A reserved or revoking slot also prevents the next loan until the previous CPU translations
are gone. A failed DMA drain retains the backing. The client arena pays for payload frames,
mapper slots and the blocks of segment descriptors that travel with the loan. A network object
that can supply multiple queue pairs also prepays both pages of its private control queue.
The remapping unit checks and drains the complete loan across its descriptor blocks.

Each remapping unit keeps queued invalidation enabled from takeover. Context, IOTLB and interrupt
entry invalidations share a 4 KiB descriptor ring with a completion word in separate memory.
The IOMMU lock serializes submissions. Each submission waits for the completion write and for the
head to reach the submitted tail. Revocation drains reads and writes before releasing a frame or
domain ID. A queue fault, timeout or failed readback prevents further submissions and admission.
Parking a routed domain batches the interrupt-entry, context and draining IOTLB invalidations
behind a single completion wait. A mapping whose publication or revocation is uncertain
keeps its frames reserved.

Interrupt remapping is mandatory and starts with an empty table. The first `sti` and bus-master
admission both need a non-duplicable isolation proof. A live domain can route up to sixteen
MSI-X entries to physical x2APIC destinations. Each checks the complete PCI requester ID. Every I/O APIC
line stays masked, and NVMe and the keyboard are polled. Without a usable unit, storage does not
start and the log says `storage: no DMA isolation`.

Early takeover uses CF8/CFC. Before taking any PCI function claims, Bedrock admits the
segment-zero windows from ACPI MCFG and checks their conventional configuration against the
ports. Covered buses then use ECAM for discovery, command writes and BAR sizing. Uncovered buses
use CF8/CFC. Enumeration walks bridges with a worklist because q35 and VMware place functions
behind them (`kernel/src/pci.rs`). A driver claims a function with one non-duplicable authority bound to the
registry, address and generation; every decode, bus-master, command and BAR transition borrows
it. BAR sizing is one restored transaction in `libs/pci-config`, and memory decode follows a
`MAXPHYADDR`-checked, page-rounded admitted range. Permission that depends on hardware state is a
non-`Copy` token minted from a fresh observation of that device, such as `ControllerStopped` after
`CC.EN = 0` and `CSTS.RDY = 0`. A device retirement that cannot be verified keeps its authority in
a bounded quarantine and halts storage selection.

Boot discovery walks conventional capabilities after sealing the PCI topology. It checks
capability offsets and rejects loops. For VirtIO block and
network functions it probes the BARs through a PCI lease, then checks the modern configuration,
notification and interrupt ranges against those windows. MSI-X table and pending-array bounds
are checked alongside the transport ranges. Boot then enables memory decode for the common
configuration, verifies the bus-master fence, resets the device and negotiates VirtIO 1.0.
It checks the required queue limits and notification addresses. A read-only block device with
`ACCESS_PLATFORM` keeps its fenced PCI lease and BAR mappings available for the root supervisor.
Once attached, the requester can read the descriptor, request and available-ring page and write
the separate used-ring and status page. All queue pairs share one IOTLB invalidation before
bus mastering starts. Four more page pairs carry sectors for block writes and
reads respectively. Each queue has 128 descriptors and room for 32 outstanding requests. The
driver publishes the whole batch with one available-index update and one doorbell.
With `EVENT_IDX` it sets the used-event index before publishing the available index,
so the device can decide when to interrupt without reading the used page.

The root attaches a memory object with ten pages per requested queue to a child world using
`VirtioBlockAttach` (32). The device's negotiated queue count, available MSI-X entries and online
processors limit how many queues are admitted.
The world handle needs `KILL` and the local memory handle needs `READ WRITE MAP`. The kernel
returns a connection generation and the queue count. `VirtioBlockQueue` (33) takes the generation
as `argument`, a zero-based shard as `length` and a zero-based page pair as `offset`. It binds
the caller's process and returns the pair's device-readable and device-writable DMA addresses.
The block witness requests all attached shards’ queue pairs in one stream of ring batches,
with at most eight queries per `RingEnter`. After a
notification it checks the used ring before reading the clock for an interrupt wait. All waits
for the same batch share a deadline.
`VirtioBlockNotify` (34) takes the generation and shard and rings the
selected queue, returning its interrupt sequence from before the notification. The kernel checks
the process and generation under the addressed doorbell's lock. Queues with distinct notification
registers can submit independently. `VirtioBlockInterrupt` (35) takes the generation as `argument`, the
last sequence as `second`, the shard as `length`, and a world-time timeout in nanoseconds as
`offset`. Its ring completion reports a newer sequence. The process checks the shared used ring to
confirm the I/O result. Exit or world teardown withdraws every doorbell and waits for in-flight
stores before reclaiming the BAR, masking MSI-X, fencing bus mastering and resetting the device.
The unit drains cached interrupt requests and DMA before reusing the slot or returning the
pages to the client.
The QEMU boot gate creates a writable scratch disk and passes a checksummed `WZBS` table naming
its segment-zero PCI requester. A writable block attachment needs that QEMU handoff, an offered
FLUSH feature and the root client's explicit write flag. The client holds an intent journal outside
the DMA loan and acknowledges each batch after FLUSH completes. It starts a replacement in a separate world with only its bootstrap endpoint.
The replacement gets the queue and replay request after the old world retires. The client
keeps writing between three kills spaced a second apart.
Each batch uses one queue, rotating between queues. Its payloads are flushed before its
receipt, which is flushed before acknowledgment. The replacement receives the client's
last acknowledged batch with its generation and memory grants. It checks the receipt and
payload before deciding to replay. The receipt contains an eight-byte digest in a replay record.
The record starts with `WZLG`, a one-byte version, a one-byte kind, a two-byte payload length
and an eight-byte nonzero stream sequence. Integers are little endian. The write and replay paths
use the batch as the sequence and check every copy in the receipt sector. Replay also reads sectors
written with the earlier receipt encoding. The gate cuts after posting data,
after writing the receipt and after flushing it. During the interrupted boot a control sector holds the replacement
before replay. The host kills that VM, checks the disk, clears the control sector and
requires a fresh machine to resume at the last surviving receipt.

The first 26 sectors form a `libs/checkpoint` extent. Two checksummed roots name up to twelve
512-byte chunks by SHA-256. A fenced writer reuses unchanged chunks and writes changes outside
the current root. After a flush it publishes the next root and flushes again. Matching retries
validate the stored bytes. Conflicting successors fail. The driver stores a 4 KiB journal page,
including opaque client state. The host provisions a checksummed starting revision with
a different seed per run and verifies that the first two updates recycle the seed bytes.
A fresh client advances the remaining state from the checkpoint through
the surviving receipt. The host independently checks the hash chain and all occupied disk slots.
This workload has one ordered stream, deterministic effects and a nonwrapping 16-bit batch id.

Verus checks the split-ring used index and the block, receive and transmit
completion decoders in `virtio-queue`. Both executors use them. The caller
supplies the submitted batch, reads device memory after publication and
checks each block status before advancing the completed index.

VirtIO network uses the same requester admission and drain with a separate device service.
Each shard has receive and transmit queues with one MSI-X entry routed to the shard's
processor. Every queue has 32 descriptors. The device reads descriptors, available rings and
transmit payloads, and writes used rings and receive payloads. The root creates a
`NETWORK_QUEUE` loan with 36 pages per pair and attaches it with `VirtioNetworkAttach` (36).
The kernel activates multiple pairs through a control queue that uses kernel-owned DMA pages.
The root opens each pair of the loan with `NetworkQueueOpen` (60) and moves its handle to the driver
through a channel. The driver obtains the pair's eighteen DMA address pairs with
`VirtioNetworkQueue` (37), then creates a thread on the shard's processor with `ThreadCreate` and
`NETWORK_SHARD`. `NetworkNotify` rings the pair's receive or transmit doorbell and `NetworkWait`
waits for its interrupts. Both doorbells share a single producer claim for
the generation. Retirement withdraws the doorbells, clears producer claims, and drains the
DMA domain before reconnect can use the client's pages.

A network queue handle names one receive and transmit pair of either card under one loan generation
(`kernel/src/queue/network.rs`). It is the only name a driver has for its pair. `READ` covers the
receive side: the DMA addresses, the receive doorbell or tail, the waits and the thread placement.
`WRITE` covers the transmit doorbell or tail. The handle never carries `DUPLICATE` and a pair opens
once in a generation, so one handle names a pair. Closing it does not make the pair free to open
again: only the end of the loan does. The handle keeps no loan alive, and every use after the loan
ends answers `DEAD`, also once the card is lent again.

A handle can move through any channel, but a loan stays with one world and one process. The first
process of that world to ask for an address is bound to every pair of the loan. A use from another
process or world answers `DENIED`, so two pairs of one loan cannot serve two worlds. A process with
such a handle in its table cannot be captured in a snapshot.

`virtio::net` drives a pair in two ways. `Queue` posts a batch and takes it back only once all of it
is done, which the benchmarks use. `Stream` posts and takes back buffers one by one, in whatever
order the device returns them, and shows the device many with one index and one doorbell. It asks for
an interrupt only through `arm`: that names the next completion as the used event, passes a full
fence and reads the used index again, so a completion that came first is seen without an interrupt.
While a driver stays busy, a device with `EVENT_IDX` sends it none.

A driver can wait for its card on the ring beside its channels, its event and a timer.
`NetworkInterrupt` (61) takes the last sequence a doorbell, tail or wait returned. Any thread of the
bound process may submit it and any may take its completion in `RingWait`; the doorbells and the
synchronous waits stay with the pinned producer. The operation leaves its ring where the card's next
interrupt finds it. The interrupt handler advances the sequence, takes that ring and wakes one of
its waiters, so a ring in which no operation has waited since the last interrupt is not woken. A
cancelled operation can cost its own ring one empty wake. The handle is checked when the operation
is admitted: closing it later leaves the operation pending. The end of the loan wakes the ring as an
interrupt does, and the operation then answers `DEAD`, unless the end of its process cancels it
first.

Verus checks the 82574L cursor and descriptor results in `e1000e-queue`.
The driver supplies the status and result bytes, orders DMA access and
publishes the tail after writing every descriptor in the batch.

The Intel 82574L path claims BAR0 and the MSI-X table while bus mastering is fenced. It
uses one receive and one transmit ring with 64 legacy descriptors each. A 66-page
client loan holds the two bidirectional descriptor pages, 32 read-only transmit pages
and 32 write-only receive pages in one requester domain. The root's `E1000eAttach` (45) selects the
processor for the remapped completion vector. The root opens the card's one pair with
`NetworkQueueOpen`, and the first successful `E1000eQueue` (46) binds the process. The bound process
can start a thread on that processor using its queue handle.
Only the bound process on the selected processor can publish receive and transmit
tails through `E1000eNotify` or wait for completion through `E1000eWait`. The combined
`E1000eExchange` gives both rings one shared polling window after publishing the tails.
It drops the driver lock before watching the interrupt sequence. After at most 20 us or
256 pauses it sleeps on the same sequence until the original deadline. Every retry checks
the process, generation and processor again before reading either final descriptor.
The driver still verifies every descriptor and frame in ring 3. The receive filter
accepts broadcast and every unicast address, because the boxes behind the device have
addresses of their own. Teardown
fences the requester, disables its engines and interrupts, then drains and retires
its DMA mappings before the client can lend the pages again.

`cargo xtask e1000e-check` runs eight warmup batches and 512 timed batches of 32 frames
on each of four processors in turn for each mode. The gate takes the median of the four
paired throughput ratios. `--timings` adds a diagnostic build. For each timed sample it
reports the count, mean and maximum for tail publication, publication start to the last
interrupt observed before completion, device handler entry to waiter wake and wake to the
return from the kernel wait. The publication-to-interrupt interval includes emulation
and interrupt delivery. It also includes the Ethernet peer when the last observed
interrupt comes from the reply. The plain qualification build omits the probes.

## 9. Storage and the VFS

Verus checks DMA admission, mapper selection and retention in `dma-loan`. The kernel
supplies the actual borrower and every slot under the mapper lock. The driver and
`wost` establish drain and flush completion. The `store-publication` transitions order
the data flush, root write, root flush and acknowledgement. They also check retirement,
allocation bounds and sparse zero reads. Recovery checks both root slots, their
extents, padding, generation order and parent seal, and accepts a torn initial
claim only against the expected root.

A manifest gives each of its pages one block of its own extent. A page is written only after every
block it names, up to the index root, and index pages keep their keys in strict order. A page finds
each entry inserted into it. These proofs go through the `Blocks` trait: a read that passes its
hash check may name blocks, and a write adds one. They do not cover the descent through a whole
index tree. The `image-store` adapter computes the hashes, encodes the root, streams the image and
reports I/O completion. The `image-authority` proof binds a lookup to its reservation and digest
and confines a read to its admitted range. Kernel code holds the immutable mount,
charges the payer and drops a failed lookup's reservation.

`survey_the_bus` tries each NVMe function in turn and keeps the first that passes. Selection holds
a function, its windows and its mapping as a lease: the candidate is isolated, disabled, admitted
to bus mastering, started and made to read block 0. A failed candidate is retired by exact
rollback before the next is tried. QEMU and VMware each present a namespace-less controller first,
so the retirement path runs on every boot.

The driver (`kernel/src/nvme.rs`, over `libs/nvme`) brings up one controller with a primary polled I/O
queue pair for FAT reads and provisioned store access. Queue size, doorbell stride, timeouts and page sizes come from `CAP`,
and every poll is bounded. Controller interrupts are masked through `INTMS`. Namespaces use 512-byte
or 4096-byte blocks without metadata. Identify Controller bounds each read by MDTS and a
128 KiB buffer. The primary pair runs one command at a time. Larger reads split, and a PRP list
describes transfers beyond two pages. Adjacent FAT sectors can share the last native read.
Admission maps the buffer before enabling bus mastering. The queue and transfer mappings stay installed while the controller runs, so command
polling keeps the IOMMU lock free. A timeout or protocol anomaly clears `CC.EN`. Once
`CSTS.RDY = 0` is observed, the driver revokes all DMA mappings and drains the IOMMU. An uncertain
stop or revocation withholds the affected frames for the boot. Reads fail while stopped.

Up to four more polled pairs each carry one batch of 32 native reads at a time.
Boot reserves their queue memory after selecting the controller. The primary
storage path stays available if optional reservation fails.
The root grants a child a range and 32 client pages. The kernel checks the range,
processor, generation and bound process, builds the commands and rings the doorbell.
The device may only write the client pages. Completions can arrive out of order.
Each command identifier must appear exactly once before the queue can be lent again.
Verus checks the production `nvme-queue` decoder, wrap arithmetic and batch transitions.
A rejected completion leaves the pending set and submission progress unchanged. The proof
assumes the words the caller supplied. Phase publication, DMA ordering and controller
shutdown still depend on the device and its driver.
Controller failure stops the other lanes too. A healthy pair keeps its queue memory
across reconnect while the old payload mappings are drained. The kernel validates every
old mapping before it clears any and waits for one VT-d drain for the whole loan.

After a read-only timeout, a fresh root grant can request readmission once every lane
has returned. The kernel retains the selected PCI command lease, verifies bus mastering
off and repeats disabled-controller admission with the same cleared queue memory.
The controller capabilities and SHA-256 digests of the consumed Identify fields must match.
The primary path must read block zero before new grants can proceed. Failed recovery
leaves the controller stopped. Outstanding commands, store writes and old grants never replay.

A disposable 16 MiB NVMe namespace is writable only under the QEMU `WZNS` handoff.
The requester, controller serial and partition table must match. The store addresses
4 KiB blocks between the two 1 MiB guards through a separate device-readable write
page. The store flushes payloads before publishing an alternate root and flushes that
root before acknowledging it. A successor owner starts with an empty index. The old
root must be retired durably before its blocks can be reused, including after a restart.
The boot check restores the loader by SHA-256 and compares it byte for byte against
the trusted boot module before executing it. It also checks a one-chunk clone, which
never runs. The writable path ends with a flush, normal shutdown and DMA revocation.

The separate `Serve` boot verifies the active index root, mounts it read-only and uses the trusted
loader module. Bootstrap 1.2 adds optional roles 8 (store) and 9 (image), and 1.3 adds role 10
(crash log). Readers still accept 1.1.
The boot world can open a digest and verify its manifest root before delegating the image.
The full digest fits a 40-byte transit record because an immutable image needs no origin
count. A namespace sent through a child bootstrap arrives dead. The storage lock holds
the mount alongside the selected controller. Raw reads, grants and controller readmission
all use the same check that excludes a mounted view. The exclusive `Worlds` mount stays recorded
when the controller stops, so it cannot fall back to raw access. Both saving and restoring an
archive require a live controller with mapped read and write buffers before reserving archive
memory and again before I/O. A mounted volume whose controller has stopped answers `IO`. The host
checks the whole disk for equality after the child reads across a sparse boundary and EOF on both
block sizes.

`libs/fat32` is a read-only, allocation-free FAT32 reader over any `Sectors` source, the same crate
on the host and in the kernel. The volume starts at sector 2048 of the namespace
(`kernel/src/fs.rs`), no partition table is read, and a volume larger than the namespace is
refused. A cluster chain is bounded by the volume's
cluster count and a directory walk by a fixed entry budget with a cycle check. Names are 8.3, and
long-name entries and the volume label are skipped. Failed speculative lookahead stops
coalescing. A request that actually needs the missing link still gets the read failure.

The VFS (`kernel/src/vfs.rs`) abstracts directories and dispatches by enum over three backends:
FAT32, tmpfs (a small fixed arena populated once at boot, `kernel/src/tmpfs.rs`) and devfs, which
names `storage` and `console` (`kernel/src/devfs.rs`). A device is its own `Node` variant, which
`vfs::read` cannot take. `libs/path-walk` resolves `..` lexically and cannot ascend; absolute
paths, escapes and over-long names are refused, and there is no root. Each `Read` names its own
offset.

The mutable tmpfs service (`libs/tmpfs`, `witness/ring3/src/tmpfs.rs`) is separate from that
boot fixture. Each instance runs in a client world with one bootstrap channel, which is the
namespace authority. The witness starts instances in two worlds and exercises their isolation.
A server reserves 32 stack pages in its child world. Four files and eight open tokens
share one 8192-byte data arena. It packs the contents in slot order and moves only
the suffix on resize, after checking the new total. No request can grow the arena. Names are nonempty components of at most
32 bytes, excluding NUL, slash, `.` and `..`. Create, lookup, read, write, truncate, unlink and
close all refuse invalid or exhausted requests. Writes and growth are atomic on quota failure,
including integer overflow. Gaps and grown or reused bytes read as zero. Unlink invalidates all
open tokens for that file. Close invalidates one token. Each instance draws a mask
from its world's random stream to separate equal open ordinals across endpoints.
Only successful opens consume ordinals. Zero is skipped. Generations prevent deleted identities
from becoming valid when slots are reused. Killing the world reclaims the service and its pages.

`native_abi::tmpfs` names its channel protocol. Every message is exactly 64 bytes with little-endian
64-bit words. A request carries the version in the high 32 bits and the operation in the low 32 bits of the
word at byte 0, token at 8, offset or truncate length at
16, payload length at 24 and up to 32 payload bytes at 32. Create and lookup take a name as the
payload; write takes data; read takes a maximum payload length. A response carries the version and status in the high and low halves of the word at 0,
new token at 8, transferred byte count at 16 and read data at 32. Shutdown ends the instance.
Tokens are scoped to the issuing endpoint, including across server restarts. Requests carry no
handles. Any holder of the endpoint may use its namespace and shut it down. The server
decodes the entire request before mutation and tears down its state on disconnect.
The client checks the reply version, status and request-specific lengths and tokens.

`RingEnter` admits file operations and console writes to an eight-slot FIFO in the submitting
world (`kernel/src/queue/work.rs`). Its first queued request pays one arena frame, returned when
the last request completes or is cancelled. A full queue or a missing frame answers `NO_ROOM`.
`OpenAt` reserves its handle slot and copies its path at admission. Each request holds the current
paying world, including a live synchronous caller's account. A single worker selects a payer through
a second service tree and rotates among the owners whose queue heads name that payer. It charges
the payer for CPU time and charges each ancestor
for submitted NVMe sectors in 512-byte units with a minimum of one per turn. A lookup advances
one component or one FAT directory sector per turn. The worker validates the pending operation
and runs it outside the locks. A queued request keeps its payer generation until cancellation or
completion, so work already admitted remains charged there even if its caller exits.

A FAT file read holds its place at the head while it seeks. Each turn caches one table sector
for each of the two chain walkers. After at most twelve table reads it either reaches the
offset or saves the cluster, visit count and cycle check for the next pass. Between turns the
request is cancellable. Only the final turn copies bytes. A 512-byte ring read can cross one
cluster boundary, costing up to three more table reads and two data reads. The first turn
also mounts the volume. This read-only path remains separate from the image store and the
mutable tmpfs server in ring 3.

## 10. Console and input

The serial log is a polled 16550 at COM1, 115200 8N1, with a loopback probe at bring-up so a
missing controller is reported (`kernel/src/arch/x86_64/uart.rs`). Records carry a level, with a
compile-time ceiling of `Info`. QEMU sends serial to standard output; VMware writes it to a log
file in the machine's directory.

The framebuffer console (`kernel/src/console.rs`) draws Noto Sans Mono bitmap glyphs, packing
pixels from the bootloader's channel masks (`libs/pixel`). Once `boot_continue` attaches a RAM
shadow of the screen, it scrolls from the shadow, so the device is not read. The framebuffer is
mapped write-combining through PAT entry 1 with exactly one alias. The console carries the
banner, echoed keys and the panic screen; diagnostics stay on serial.

The PS/2 keyboard (`kernel/src/arch/x86_64/i8042.rs`, `kernel/src/input.rs`) is brought up after
interrupts are on. `libs/ps2-keys` decodes scancode sets 1 and 2 and reads the set in use from the
arriving bytes, because the configuration byte and the identity reply are both unreliable. Since
every I/O APIC line stays masked, a poller thread drains the controller every 10 ms. An exclusive
keyboard handle in the root world routes translated keypresses to the ring reader. Closing the
handle returns input to the boot thread's echo loop. Every fixed device is reached through one
permanent typed port claim in `wost`, and a claim reserves every port its accesses drive.

## 11. The build, the image and the gate

`xtask` builds the kernel and writes the MBR, the FAT32 partition and the VMware descriptors in
Rust with no external imaging tool, on Linux and on Windows with the GNU toolchain. Rust is pinned
in `rust-toolchain.toml`. Every vendored binary has a SHA-256 in a `CHECKSUMS` file, and image
assembly reads Limine once and writes that same checked buffer. `supply-chain/inventory.txt` gives
every locked crate a reviewed license row, and the only source is crates.io. Kernel builds pass one
exact rustflags list with `--remap-path-prefix`, so shipped debug information names no host path.

The QEMU machine is fixed (`xtask/src/qemu.rs`): `pc-q35-9.2` under TCG with
`-cpu max,hypervisor=on,tcg-cpuid=on`, 512 MiB, an `intel-iommu` with interrupt
remapping, a PCI bridge, two NVMe controllers, an isolated VirtIO network device, a VirtIO
block device behind a PCIe root port, EDK2 firmware and the `WZDH` table. Block is read-only
except on the shipped scratch workload. The release self-test runs on two processors with
4 KiB NVMe blocks. The shipped workload runs three four-processor machines on the same scratch
disk, the last with 4 KiB NVMe blocks. Debug self-test and degraded boots use one processor.
QMP drives controlled boots over bounded exchanges. The serial deadline still applies if QEMU
closes its output before it exits.
`cargo xtask vmware` generates `vm/self-test/` or `vm/shipped/` with the same devices in VMware form
and four virtual CPUs. With `--vmx-smoke` it generates a separate one-processor machine with
nested virtualization enabled. Its transcript and the opt-in KVM run each require exactly one
confirmation of the guest and its clones and a clean one-check verdict. The normal gate compiles the VMX
image's feature set but never enters a guest.

With `--boxes` it generates `vm/boxes/`: the shipped kernel with the box program, four processors,
2 GiB, nested virtualization and an 82574L on VMware's NAT network. The second NVMe namespace is a
FAT32 volume that holds the boot media as `BOXES.IMG`. The kernel follows a file's cluster chain
from its start for every 512 bytes it reads, so the volume has 64 KiB clusters, and FAT32's least
cluster count makes it 4 GiB. The orders are those of `box-check` under a key drawn for the
generation, without the ones for a box that owns a device, since this machine has none to spare. The boxes ping the NAT gateway, which generation reads from Workstation's
`vmnetnat.conf` (`nat.conf` on Linux) and keeps in `network-peer.txt`, and take host numbers 21 to
39, below the addresses VMware leases. `qualify-vmware --boxes` reads the media back from the
namespace, requires that its orders are the ones this revision writes, and derives from them the
reports the transcript must hold. It judges them with the code `box-check` uses. It also requires
the generated image identity, an image equal to a fresh build, no DMA fault and no panic.

`libs/linux-boot` plans how a Linux kernel enters a guest through the 64-bit boot protocol entry.
It accepts a relocatable x86-64 bzImage with boot protocol 2.12 to 2.15, a high-loaded 64-bit
entry and a power-of-two kernel alignment. Guest RAM must be page-aligned, above 1 MiB and at most
3 GiB. The crate has no EFI handover and follows no setup-data links in the image.
The protected-mode body, without the setup sectors, goes to the lowest address aligned to the
kernel alignment at or above both 1 MiB and the image's preferred address. The image's whole
`init_size` window from there must fit below the end of RAM and below 4 GiB. The guest low pages
are fixed in `libs/linux-boot/src/layout.rs`: page 0 is unused, the zero page is at `0x1000`, the
command page at `0x2000`, the boot GDT at `0x3000`, five identity-table pages run from `0x4000`
to `0x9000` and the setup-data page is at `0x9000`. `stage_boot` takes a `BootRequest` and writes
the zero page, the command page and the setup-data page into the caller's `BootPages`. The zero
page carries the image's setup header with `realmode_swtch`, the heap fields and the hardware
subarchitecture cleared. It sets loader type `0xff`, `code32_start`, the command-line pointer, the
initrd's address and size, the head of the setup-data list and an E820 map. That map reserves `0`
to `0xa000`, gives `0xa000` to `0xa0000` as RAM, reserves `0xa0000` to 1 MiB and gives 1 MiB to the
end of guest RAM as RAM.

An initrd, when its size is not zero, goes to the highest page-aligned address that ends at or
below both the end of RAM and the image's `initrd_addr_max`. It must start at or above the end of
the kernel's `init_size` window. The caller can name a page-aligned range for ACPI tables and the
address of their root pointer inside it. The range lies in one E820 region above the boot pages,
clear of the kernel window. The map reserves it, `acpi_rsdp_addr` carries the root pointer, and an
initrd that would overlap the range goes below it. The setup-data page holds one `SETUP_RNG_SEED`
node with the caller's 32-byte seed, which Linux mixes into its random pool and erases. Each guest
needs its own secret seed. The caller writes the initrd and the tables.

The command line holds no NUL and fits both the image's `cmdline_size` and
the page with its terminating NUL. The boot GDT page takes a flat 64-bit code descriptor at
selector `0x10` and a flat data descriptor at `0x18`, with limit `0x1f`. The crate names both
descriptors and writes no GDT page. `write_identity_tables` fills one
PML4, one PDPT and three page directories. They identity-map guest physical 0 up to the end of
RAM rounded up to 2 MiB, using only 2 MiB supervisor read-write leaves. A directory that RAM does
not reach stays empty and its PDPT entry stays not-present. The entry state is RIP at the
kernel's load address plus `0x200`, RSI at the zero page, CR3 at `0x4000` and RFLAGS `0x2`.
`stage_boot` checks everything before its first write, so a refusal leaves every page unchanged.
`cargo xtask linux-image-plan <bzImage> <RAM-MiB> [CMDLINE [INITRAMFS]]` stages an image on the
host and prints this plan. The box monitor stages the same way in ring 3.

`cargo xtask linux-image` writes the reference image to `target/linux/`: `vmlinuz`, `initramfs` and
`root.img`. `supply-chain/linux-image.txt` pins each input by URL and SHA-256. `curl` downloads an
input into `target/linux-inputs/` once, and every run refuses one whose digest differs. The same
inputs give the same bytes on any host. `vmlinuz` is Alpine's stock virtual-machine kernel. The
modules come from Alpine's module image for that kernel, which the host's `unsquashfs` reads. The
initramfs is a newc cpio holding busybox, its C library, `/init` and the modules for virtio block,
network and entropy devices, NVMe, squashfs and overlayfs, in load order. The virtio PCI and
generation identifier drivers are built into that kernel. `/init` mounts the first virtio block
device read-only, puts a tmpfs overlay over it and starts `/usr/sbin/box` as process 1. `root.img`
is an uncompressed squashfs holding the Alpine userland, `crun`, `jq`, that script and one small
OCI image layout.

The guest scripts are in `xtask/src/linux_image/guest/`. `box` turns off terminal echo, prints
`box: ready` on `ttyS0` and then reads one command per line. The output of a tool may precede the
answer, and the answer is one line that starts with `box: `.

| Command | Does | Answer |
|---|---|---|
| `id` | draws 16 bytes from `/dev/urandom` at its first use and keeps them until power off | `box: id HEX` |
| `net ADDRESS PEER` | gives `eth0` the address with a route to the peer and pings the peer once | `box: net ok` or `failed` |
| `disk` | hashes the block device's first MiB past the page cache, then writes 1 MiB to the overlay and reads it back | `box: disk SHA256 ok` or `failed` |
| `drive write` | writes 1 MiB of random bytes to the NVMe disk, then hashes what it reads back past the page cache | `box: drive SHA256 ok` or `failed` |
| `drive read` | hashes the first MiB of the NVMe disk | `box: drive SHA256 ok` or `failed` |
| `run` | unpacks the stored OCI image into a bundle and runs it with `crun` | `box: run ok` or `failed` |
| `reseed` | waits up to 10 s for the kernel to log a reseed after a virtual machine fork | `box: reseed yes` or `no` |
| `off` | powers the machine off | `box: off` |

Any other line answers `box: unknown command`. Copies of a box frozen before its first
`id` each draw their own value once a new VM generation has made the kernel reseed. `run` takes tar and gzip layers with whiteouts and
the image's command, environment, directory and numeric user; it fails on a user given by name.

`cargo xtask box-check --kvm` requires one Linux box and sixteen clones of it. It needs a Linux
host with nested VMX, `unsquashfs` and 2 GiB for the machine, and builds the reference image when
`target/linux/` lacks it. It draws a key, signs the orders and writes them with the images to
`boxes.img`, which QEMU offers as a read-only VirtIO disk. The network is QEMU's user network,
whose gateway `10.0.2.2` answers pings. The first box boots, is frozen, and then answers `disk`,
`net`, `run` and `id`. Its clones run eight at a time, each in its own trust group, and answer
`reseed`, `net` and `id`. One more clone copies the running box. Another is given more runs of the
container than it can finish meanwhile and is killed at work. The machine has a second NVMe
controller with a blank disk of 16 MiB. A box that owns it writes to it, is refused a copy of
itself, and is killed. A second box then owns the controller and reads the disk. The check compares
the reports with the ones the orders call for, wants fewer container runs from the killed box than
it was given, and accepts no other report:

- one `box: ready`, from the first box, and none from a clone;
- a frozen image that had answered no `id`;
- the SHA-256 of the first MiB of `root.img` from inside the guest;
- a reseed, a ping and an identity of its own from each clone;
- one digest of the second controller's disk from both boxes that owned it;
- a refusal of an order for that controller while a box owns it;
- a refusal of an order under another key, of a replayed one and of a clone across trust groups.

With `--vmware-devices` the machine has no VirtIO device. An `e1000e` joins the same user network
and the media is a file on the NVMe volume, laid out as in `vm/boxes/`. The controller that a box
owns is still another one, since the kernel keeps the one with the volume. The required reports are
the same.

It prints how long each clone took and how much of that it ran, from its `world-clone` record. With `--microvm` it first boots a
Firecracker microVM with 128 MiB, the same initramfs and one processor on the same machine, takes a
full snapshot and prints how long each of sixteen requests to load and resume it takes. The microVM
runs directly on the host's KVM, one level of virtualisation above a box in the check. On a failure it writes the machine's
screen, with the last lines the guests printed, to `target/box-check.ppm`. The check is outside the
gate because hosted runners need not offer nested VMX.

The `selftest` feature builds the in-kernel checks in `kernel/src/selftest.rs`. They write a
serial verdict and signal QEMU through its `isa-debug-exit` port. The shipped kernel omits them.
`cargo xtask ci` checks formatting, Clippy, host tests, the supply chain and vendored digests.
It boots the self-test kernel in release and debug. The shipped kernel must settle without
a panic, record the witness's exit with status 0 and consume an injected key. The gate also
checks recovery after VM loss, degraded boots without x2APIC and without an IOMMU, and the NVMe
store on both block sizes. `README.md` lists the steps and the tasks outside the gate.

The gate judges a boot only by boot records (`libs/boot-record`), the panic record and the exit
code. A boot record is one serial line, `[info ] record v10 <kind> <key>=<value>...`, that the
kernel writes beside the sentence a person reads. The kinds are `verdict` (`passed`, `failed`,
`expected`), `fact` (`name`, from a closed list), `protections` (`wp`, `smep`, `smap`, `umip`,
`nx`, each `0` or `1`), `memory` (`colours`, the cache colour count), `processors` (`online`, the
processors brought online), `ran` (processors that ran non-idle work), `qualification`
(generated image identity), `world-clone` (elapsed `ns` and the caller's own processor time `ran`),
`world-resume` (elapsed `ns`), `recovered-panic` (`sequence` and the text's `bytes`), `exit`
(`status`) and
`fault` (`vector`, `error`, `address`, `rip`). The self-test boot
requires more than one colour: its `-cpu` line sets `x-vendor-cpuid-only=off`, so QEMU's
AMD-branded TCG processor answers `CPUID` leaf 4. Every field is required and in order, and
numbers are canonical decimal.
A line that opens as a record but has an unknown version, kind, field or fact fails the boot.
Each boot names the records it requires (`xtask/src/qemu/boot.rs`, `xtask/src/qemu/serial.rs`),
and `qualify-vmware` reads a VMware transcript the same way. The `FAILED` sentences of a
self-test name failures for the message only.

`cargo xtask crash-log-check` is outside the gate. It boots a kernel built with the `crash-probe`
feature, which panics once a program has made a call, unless the boot recovered a panic. It then
resets the machine over QMP with its memory kept. The second boot must write the `recovered-panic`
record and log the same text with at least one trace record, and the supervisor must exit with a
status made from the SHA-256 of all the text it read. The image builder refuses a shipped image that
carries the feature's marker.

`cargo xtask replay-check` is outside the gate. It boots the shipped kernel once with a third ring 3
program, `bedrock-replay` (`witness/ring3/src/replay_service.rs`), in place of the witness. Its
supervisor (`replay_supervisor.rs`) records two programs of `replay_programs.rs` and replays each
log 100 times from the snapshot it was recorded from, a third that goes on past its checkpoints, a
fourth that calls out of its world and a fifth that parks where it cannot be captured:

- The steady program races a message against a timer eight times and draws random bytes after each.
  It folds every answer, time and byte into one word, writes that word to a page it maps at an
  address the kernel drew, and stops at a `Checkpoint`. The supervisor sends the messages after
  random delays while it records. Every replay must reach the same `WorldDigest`, read the whole log
  and exit with the same word.
- The flaky program copies a drawn number of bytes to a drawn place in a slot and fails when they do
  not fit, about one run in four. The supervisor records runs until one fails. Every replay of that
  log must fail with the same draw.
- The wandering program fills 64 pages, stops at two checkpoints and is captured at each. After each
  it reads a message, reserves and maps memory, opens and closes handles and draws, and all it is
  told ends in its status. Its log replays from its first record, and from each later `Start` on the
  snapshot that this names (`replay_onward.rs`). Each replay must reach every checkpoint left in the
  state it was recorded in and end as recorded. A replay that meets a later `Start` with one bit of
  its time changed must stop at that record.
- Both of its later snapshots are exported whole, and the second also as an increment, which must be
  at most a quarter of the whole. The increment is imported over the import of the first. Each
  import must have the digest of its original, and the log must replay from it as from the original.
  An increment offered with no base, with another one, for another number of cache colours or with
  one bit changed must be refused.
- The calling program draws 12 KiB and makes a `Call` out of its world, 32 times. Its log has room
  for one turn and 16 KiB more, so it wraps at least four times. The supervisor
  (`replay_follower.rs`) reads what was written before it answers a call, which gives the room back,
  and hands it to a replay that has started already, in parts of 1 to 1500 bytes cut without regard
  to records, into a second object of the same size. That replay must reach the same digest, read
  the whole log and end as recorded.
- The straying program stops at a `Checkpoint` with a stack pointer no thread may start on, so its
  capture must be refused. A later `Start` is then put into its log where it leaves, with the key,
  identity and time of its world. The replay must stop at that record.

Then one byte of the steady log is changed at a time: in the value of a completion, in the value a
call returned and in a sequence number. Each replay must stop before its checkpoint and name that
record and that check. A replay with one drawn byte changed must reach the checkpoint, since a log
supplies those bytes and does not compare them, and its digest must be another one. That shows that
the digest covers memory.

The task counts the kernel's `exit` records: 101 equal ones from each of the first two programs,
seven from the third, two from the calling one, and the supervisor's agreement. A supervisor that
finds a claim broken exits with a `native_abi::witness::replayed` status that names it, and the task
prints that. No part of the check runs on two machines: an import here is read by the kernel that
wrote it.

`cargo xtask durable-check` is outside the gate. It boots the shipped kernel with a fourth program,
`bedrock-durable` (`witness/ring3/src/durable_service.rs`), on one machine without a network card.
A recorded world runs `libs/net-core` over its one channel, an Ethernet frame to a message, and a
server that answers each TCP request with the count and a running hash of all it received
(`durable_server.rs`). The gateway (`durable_gateway.rs`) carries frames between that world and a
client with a stack of its own (`durable_client.rs`), which sends 48 requests of 1 to 3000 random
bytes, one at a time.

- **Commit rule.** The gateway copies the primary's log, record by record, into the standby's log
  object. It takes a frame from the primary, then reads the log's position, and releases the frame
  only when it has copied, and handed to a standby that runs, all up to there. The answer to a
  request that the copy does not hold fails the check. The mean time a frame waits is reported; the
  root's clock moves by 1 ms, so only the mean over a run says anything.
- **Loss.** The gateway kills the primary at a drawn step of the stream and does not look at the log
  again. The world that takes over with `LogTakeOver` is in even rounds a replay that followed the
  copy, and in odd rounds one started after the loss. It gets a new channel, and TCP sends again
  what the loss dropped.
- **Claims.** The client must see no reset, no byte beside its answers and no wrong answer. The
  server exits with the state the client computed. A replay of the whole log, both halves, must
  reach the `WorldDigest` of the world that took over, read every record and end the same.
- **Rounds.** There are at least 16, and more, up to 96, until the loss has fallen before the copy
  held the request, between that and the answer, between the answer and its release, and between two
  requests. In two rounds of four the gateway waits for the request's record before it reads a
  frame, or the second case would be rare; the other two leave the order to the kernel. A round
  fails after 30 seconds or 512 KiB of log.

The world that took over has no standby, so its frames are released at once. A broken claim ends the
gateway with a `native_abi::witness::durable` status that names it and the round.

`cargo xtask takeover-check` is outside the gate and needs a Linux host with KVM. It builds one image
with the kernel's `qemu-kvm` feature and the program `bedrock-takeover`, which every machine runs.
`tools/qemu/network-tap.py` makes a user, network and PID namespace with one TAP interface at
10.77.0.1/16, and xtask runs itself again inside it (`xtask/src/qemu/takeover.rs`). The machines are
children of that process, which is the first of the PID namespace. When it or the xtask that started
it ends in any way, the kernel kills them all, also one that is stopped.

- **Hub.** Each machine's card is a `-netdev dgram` on two loopback ports. The hub (`takeover/hub.rs`)
  forwards frames between the machines and the TAP interface one at a time and learns where an address
  is from every frame it carries, as a switch does. Frames for the service's address go where it was
  last heard or, after half of the losses, to every machine. So a late frame of an old primary moves
  the address back, and the client's wait shows it. A frame a receiver has no room for is lost.
- **Client and arbiter.** Both use Linux's own network at 10.77.0.1. The arbiter is
  `takeover::Arbiter` on UDP port 7101. The client opens one TCP connection to 10.77.0.2 port 7 for
  the whole check, sends requests of 1 to 3000 drawn bytes one at a time and compares each answer with
  its own count and hash. It pauses up to 20 ms between two requests while nothing is timed or lost.
- **Losses** (`takeover/loss.rs`). Six kinds, each at least twice: the primary killed, the standby
  killed, the link between the two cut, the primary cut off from everybody, and the primary or the
  standby stopped with SIGSTOP and continued with what had queued. Each falls at a drawn point: after
  a part of a request and a pause, in which the part may reach the standby's log, between a request
  and its answer, between two requests, or after a part of a later snapshot that is not the last. The
  hub holds every frame while it checks the point and takes the machine or link away, and tries again
  at the next request if the point has passed. No frame that a machine sends after that moment is
  carried. No loss falls while a machine asks for a term.
- **Ends.** Of the two losses of a kind that is not a kill, one ends at a drawn time of up to 6
  seconds from its start, whatever has happened by then. The other ends as the arbiter's grant of the
  next term is carried, before its holder has spoken, or up to a second after the service answers
  again. Then the pair must be whole: the machine that lost its term gives up what it had and follows
  again, and after a kill a new machine joins. One standby is killed after a primary was, so that a
  primary that was a standby itself loses the other one. In half of the seeds the last primary is
  killed after the client's connection has ended, up to 300 ms later or once the standby has the
  server's last checkpoint, and the survivor must end like any other.
- **Terms.** A loss is followed by exactly one new term. One that ended at a time of its own may also
  leave the pair in its term, which counts once five seconds pass without a claim. The check compares
  the newest term with this before each loss and before the end, so a pair that splits when nothing
  was taken away fails.
- **Delay.** Standbys are killed first, until the same primary was timed with both kinds and alone:
  4000 answers each, after 500 that are not timed. The check prints the median and the 99th
  percentile. The delay of a pair includes the hub's reading of the link and the work of a second
  machine on the same host, so it is more than two hosts would show. For each loss the check prints
  the longest wait for an answer until the pair is whole again, with any second stall that the return
  of the old primary brings. It holds none of them to a target.
- **Judged by the frames** (`takeover/judge.rs`). The hub reads the link's TCP streams
  (`takeover/link.rs`) and holds the machines to these rules:
  - Each sequence number of the service's stream has one value and the stream has one start, whichever
    machine sent it. No machine resets it.
  - Only a machine to whose identity the arbiter granted a term sends from the service's address, and
    each term has one holder.
  - A paired primary acknowledges only client bytes that had been carried before the log, up to the
    position its standby last confirmed, crossed the link. All later bytes lie behind that position.
    While the link is cut nothing is confirmed, so this limit stands still.
  - Once the holder of a later term has sent from the service's address, no earlier one acknowledges
    more than had been carried by then. An answer it sends late is no fault until five seconds after
    the loss has ended and the new holder has spoken. From then on it sends nothing from that
    address.
  - The holder of the newest term never acknowledges less than the client has been told before.
- **Judged by the reports** (`native_abi::witness::takeover`). A machine that reports a term must have
  been given it. One that follows another term has given up its copy of the last. Every digest of a
  standby is also a primary's, with one exception for each takeover: the newest that the standby had,
  if the primary it followed was killed and had reported nothing after the last digest the two share.
  In a whole run at least one digest that a standby's live replay reached is among them. The
  survivor's replay ends with the digest of its last checkpoint, and every server ends in the
  client's state. A panic, a fault, an IOMMU fault, any other exit status or the end of a QEMU that
  was not killed fails the check.

Each step has 120 seconds. The check prints its seed. `--seed=N` repeats the kinds, points, ends and
order of the losses and how the service's frames are carried. It does not repeat what depends on the
machines and the host: which kind of standby a machine becomes and so how many more standbys are
killed for the delay, how many requests are answered, and when within a request a loss falls.
`--loss=KIND` tries one kind twice and times nothing.

`cargo xtask echo-check` is outside the gate and needs a Linux host but no privileges. It boots the
shipped kernel with `bedrock-network` twice, on the VirtIO card and on the 82574L, and talks to all
three tenants from the host's own TCP stack (`xtask/src/qemu/echo.rs`). QEMU's user network joins
the two. It forwards host ports on `127.0.0.1` to each tenant's address: to the echo port, to one
that the tenant's filter drops and, where the filter passes one, to a port without a listener. The
hostile tenant's two programs have a guest port each. A guest port has one host port, because the
guest sees only the client's port and two host ports would let two open connections look like one.
QEMU listens with a backlog of one and the host drops what comes faster, so the check connects again
only once Linux shows that QEMU has taken the connection before. QEMU binds the host ports itself
and the check asks it which they are, so several checks can run at once. For an address QEMU has not
seen, it asks by ARP and holds the packet, so a tenant need not announce itself. The guest does not
say when it is ready. The check retries a refused connection to each program until one byte comes
back, and after that every failure counts.

First the listener of the first tenant moves. Eight connections are half echoed and stay open while
48 more come from eight threads without a pause, and the first program accepts 16 in all. Every byte
must come back, the held connections must finish, and the first program's exit status must say that
it gave the listener away.

The connections carry bodies of 1 byte to over 1 MiB, with sizes around a segment, a message of an
area and a receive buffer. Each has bytes of its own and is compared byte for byte. The scenarios
are every size in turn, a body read only after the host has closed its sending side, resets by the
host with an answer unread, a connection to the port without a listener, both tenants from eight
threads, and 24 connections to one tenant, of which 16 stay open until every area is in use. QEMU
accepts a connection before the guest answers, so a refusal shows as an end before the first byte.
It must come within 30 seconds, since QEMU itself gives up after 75. A connection to a port that a
filter drops, 10 of the first tenant and 9 of the second, must neither end nor bring a byte for 3
seconds, and the count of frames that filter refused must have grown.

Then the hostile tenant works beside the others. One of its programs takes one connection, floods it
for as long as the host reads, raises the stack without pause, returns no slot of what it is sent
and leaves 16 more claims unread. The other asks for ports it cannot have, tries its claim with a
wrong word and with a wrong generation, then the true one twice, and guessed generations of every
place in the table. All but the true one's first use must be refused. Each then searches its whole
session for a marker that the host puts into every KiB for the other tenants, and for bytes it was
sent itself, without which the search would prove nothing. At last each breaks the protocol in the
way the host names: an unknown request, a short one, an index outside its ring or a length over its
slot, two for each card. The last two come with a ring full of requests that the stack would only
refuse, so nothing else ends the session. Its session must end. The flooder says so in its exit
status, and the other reads on and must fault at the first byte of the session. The flood must go on
when that session ends, and ends itself when the host closes its sending side.

The host times 4 MiB each way through the first tenant alone and beside the flood and prints both.
Beside it they may take 8 times as long, and the flood must have moved a quarter of a MiB meanwhile.
This shows that a flood does not starve another tenant.

The host then stops the second tenant, sends the same 4 MiB through the first and stops that. What
the counts grew by between the two ends belongs to this traffic. The bytes the stack copied for the
program must be exactly those sent, and the frames must hold more. The check prints the frames and
bytes each way, the kernel entries of the three worlds per frame and the stack's copies per frame. It
holds none of these to a target. The driver copies each frame between the card's buffer, its own
memory and the ring as well, which the numbers leave out.

After each program's end the count of frames that reached a tenant with another's hardware address
must be zero.

The check reads the ends of programs from the kernel's `exit` and `fault` records. Each expected end
must come where it is due and once, up to the supervisor's and the loader's agreement. Any other end
or fault, a panic record, an IOMMU fault, a wrong or missing byte and a connection that hangs each
fail the check. One deadline of 300 seconds covers each machine. The host ends it two seconds after
the last program.

The check does not show how tenants share the card and the stack, only that none starves. A frame
that the driver gave to the wrong tenant shows as a stray only where a filter let it into the ring,
so chiefly at the hostile tenant, which has none, and only while that tenant lives. The stack puts
no tenant in a dead one's place, so the reuse of session memory by a later tenant is not exercised.

## 12. Models

`models/Clone.tla` checks two readers racing the last handle close and immediate slot
reuse. Both prepare two process threads. A failed restore retires every prepared thread;
a committed world dispatches each exactly once before it can enter user mode. Kill blocks
entry, and backing references survive through the last translation flush. The caller offers one
endpoint to both: the first clone to commit takes it before its threads run, and a refused one
leaves it.

`models/Inherited.tla` starts with one sealed executable and two eligible
descendants. It checks quota refunds, two aliases per child, failed assembly
and parent death through the last flush and source slot reuse. Flush completion
is a hardware event. Cleanup has weak fairness.

`models/Freeze.tla` checks two process slots, one child debit and two resumes. It checks
that every charged thread is parked with a drained ring at freeze. The capture guard
holds that cut against resume while continuations are read and clears on success or
failure. Resume and kill release waiters even if a wake races with registration or arrives late.
`models/ParkRing.tla` checks the process-level checkpoint ordering when a sibling
publishes ring work and exits before its thread charge is released.

`models/DmaLoan.tla` checks two successive targets, a sibling and two mapper slots.
It admits a claim that finishes during retirement. Reuse needs a drain and cleared slots.
Four mutations admit a stranger, skip the mapper check, release before flushing, or
reuse an undrained loan. This model abstracts hardware completion as an event.

`models/DurableReceipt.tla` checks persistence ordering, partial writes, driver replacement
and power loss. Mutations omit the data barrier or accept a receipt for another operation.

`models/Ring.tla` checks ring admission: no dropped completion, reservations equal to unreported
operations, and never more completions than operations. `models/RingMemory.tla` checks index
publication with terminal ownership. `models/FileTurns.tla` checks a world FIFO with two slots,
three requests, two payer identities and at most one yield per request. Cancellation can release
a pending slot before removing its work. Every running turn owns the pending operation it names,
keeps the submitting payer through selection and slot reuse, charges that payer once per turn,
and ends if the worker and cancellation steps make progress.

`models/Wakeup.tla` checks the `libs/wake-state` word against a
wake and a timeout over two waits: a blocked thread stays reachable by a waker, and a wait completes
once, by a claim on that wait. `models/Shootdown.tla` checks `libs/tlb-generation` on three CPUs
with two concurrent unmaps: a frame is freed only when every CPU that holds its translation is off
the space with a slot seen below the flush, and every flush wait ends. `models/IdleRoot.tla`
checks the root an idle task keeps on three CPUs and two threads: a processor with the root loaded
publishes it, the root is freed only after every processor has left it, other kernel threads run
on the kernel root, and the reclaim ends. `models/PcidShootdown.tla`
checks the kernel's slot publication, retagging and shootdown acknowledgements across two spaces
and two processors. `models/Pin.tla` checks the
benchmark's counted pin on a world node. A world's frames stay allocated while it is pinned, and
no pin is counted after the pin word closes. `models/PinPerCpu.tla` checks the kernel's
per-processor publication scheme over two processors and three generations. It checks frame
lifetime and that a closed world drains
while admission races with slot publication and the scan. `models/PinQuiescence.tla` checks the
same obligations when teardown snapshots each processor's sequence and unrelated worlds keep
taking pins. `models/Call.tla` checks the `libs/channel-state` call cell over two calls on one
cell, racing reply, close of the reply right, cancel, timeout and the death of either side: each
call has exactly one outcome, a reply right succeeds at most once and only on the call it names, a
received call is never peer closed, and each moved handle is in exactly one place.
`models/ProcessExit.tla` checks two exiting threads with independently borrowed records, a
world kill and a waiter arriving before or after publication. Counting at unbind lets the
observer wake with a slot still charged. Ignoring a borrow releases a record too early.
Ignoring a kill lets the last worker's status replace it. Progress assumes that borrows
end and the reaper runs.
`models/ProcessEvent.tla` separates publication from wakeup and covers overlapping
notifications to two waiters. Removing the final count check strands a sleeper.

`models/ServiceLoan.tla` checks a sampled three-hop delivered loan against cancellation, cell
generation reuse and payer death. Its unchecked-ancestor mutation admits a charge after the
middle call ends. It abstracts each validation as one sample and does not model the elapsed
interval between scheduler charges.

`models/Rehome.tla` models both ends of one channel moving while writes, closes and world
teardown race. At rest each live end names its peer's current record or reports its dead peer
closed. Each entry is in exactly one place. No two moves wait on each other. Both moves and
writes follow a bounded number of records. While both ends live, a write cannot report its
peer closed. A write can answer busy only if the peer began a move during the write.

`cargo xtask model-check` uses the digest-pinned `tools/tla/tla2tools.jar`. Each mutation in
`xtask/src/model.rs` must violate its named invariant. The Rehome cases include frozen-commit,
write-once, `Rehome.small.cfg` and `Rehome.third.cfg`. Both configurations completed the liveness
checks for peer closure and termination of every move and write. The small case covers two worlds
and one move per end. The third-world case covers one move by A across three worlds while B stays
put. TLC checks liveness after completing the state graph. `--part=K/N` runs
every Nth configuration from the Kth, so machines can share the work. Each invocation keeps
transcripts and checkpoints under its own `target/model-check` directory.

Both wider searches stopped without a verdict on December 14, 2026.
The three-world safety run at `8d9c7f07` used
`Rehome.cfg` without its temporal properties. It reached depth 32 with 880,221,421 distinct
states and 242,030,235 queued. The `Rehome.bounce.cfg` run at `2bb946d8` predates the state
reduction in D-884. It reached depth 33 with 1,129,745,928 distinct states and 323,305,435
queued. Neither reported a violation through those observations.

To run the full three-world configuration including liveness, run from `models/`
`java -XX:+UseParallelGC -cp ../tools/tla/tla2tools.jar tlc2.TLC -config Rehome.cfg Rehome.tla`.
Repeat for `Rehome.bounce.cfg`, `Rehome.no-recheck.cfg`, `Rehome.tip-teardown.cfg` and
`Rehome.write-uncapped.cfg`. The last three must violate `Bound`, `Link` and `WriteBound`
respectively.

## 13. What the kernel trusts

- The bootloader and CPU honour their mapping and instruction contracts. Parsers bound every
  reported range but cannot make an unmapped physical address safe to read.
- Firmware describes the machine. ACPI tables are read only from ACPI memory through
  `EarlyFirmwareMemory` and `FirmwareMemory`, after their length, checksum and signature check
  out. The MADT's I/O APIC addresses and the DMAR's register base are trusted once admitted as
  device ranges.
- The `WZDH` table and the QEMU TCG CPUID tuple are trusted configuration on the two hypervisors.
  A hostile monitor can spoof CPUID, so they attest nothing elsewhere, and bare metal refuses to
  boot.
- A device can ignore writes, so state that gates memory or interrupt safety is read back or its
  uncertainty is retained. Where an x2APIC MSR write offers no readback, the architecture is
  trusted.
- A device that ignores Bus Master Enable is unconstrained until the entry fence, and a device sees
  the physical addresses of its buffers, because the domain is an identity map.
- A device handed to a guest is reset by its own function level reset, and its MSI-X table and
  configuration space have no second path through the pages of its BARs that the guest sees.
- A hypervisor serves no backdoor to ring 3. Ring 3 runs at IOPL 0 with no I/O bitmap, but VMware
  answers its backdoor port from any privilege unless the machine sets
  `monitor_control.restrict_backdoor = "TRUE"`, which the generated `.vmx` does. A self-test
  requires that the probe faults.
- `qualify-vmware` checks the transcript from a fresh VMware boot. The release owner captures
  that transcript from the exact build because the guest lacks a per-boot challenge.
