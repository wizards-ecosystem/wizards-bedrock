# Decisions

`docs/decisions.md` is Bedrock's decision log: every decision that still governs the kernel, one
entry each, grouped by subsystem. Ids are stable; a gap is a retired decision, kept in git history
at tag `v0.3.0`. A new decision takes the next free
number and is added here, as one entry or as an amending id on the entry it changes.

## Language and boundaries

- **D-01** The kernel is Rust on the stable channel with no nightly feature, because the borrow
  checker removes use-after-free and data races in ring 0.
- **D-13** All `unsafe` lives in `wost`, the one privileged crate (boot, paging, MMIO, port I/O,
  DMA, context switch, interrupt entry), and every other crate is safe Rust over its abstractions,
  so the memory-safety trusted base stays small. `kernel/` carries `deny(unsafe_code)`, not
  `forbid`, because `wost::entry!` expands `allow(unsafe_code)` boot glue into it; that glue,
  `linker.ld` and `build.rs` stay in the binary crate because a linker may drop `#[used]` statics in
  an rlib (D-21).
- **D-14** Faults are contained by restarting a service under a supervisor, never by unwinding: a
  kernel panic reports and halts, and address spaces and rings are the isolation boundary for user
  code.
- **D-30** Bit layouts and arithmetic with no hardware behind them live in host-tested `libs/`
  crates and `wost` only loads the result, because a wrong descriptor bit shows up only as a triple
  fault; `libs/x86-tables` holds the GDT, IDT and TSS encodings.
- **D-41** `unsafe` enters `wost` for three reasons only: a novel abstraction, a measured
  performance need, or FFI and the platform; every export is sound against any safe caller. A safe
  instruction adapter takes the narrowest typed operand that proves its precondition, the raw
  instruction is visible only to its sibling module, and `wost` has no unrestricted `pub unsafe fn`
  (D-266).
- **D-480** The ring 3 runtime `witness/rt` is the second crate that may write `unsafe`, beside
  `wost` and not a `wost` feature, because ring 3 needs `_start`, the `int 0x80` gate, the ring view
  and probe instructions but none of the kernel's statics, Limine glue or locks. Each export is
  sound for any caller: a probe is the instruction that ends the program, the ring view is handed
  out once, and a jump is taken only into the kernel half. Its `entry!` expands `allow(unsafe_code)`
  glue into the witness, which therefore carries `deny`, not `forbid` (amends D-13).
- **D-593** `witness/rt` sets a user-half thread base only to a `&'static u64`, and its `call`
  faults on any other user-half `ThreadBase`, rather than making `thread_word` unsafe, so the
  witness stays free of `unsafe` and `fs:0` never reads memory a live reference covers.
- **D-183** Code that runs in kernel context is Rust, and no language runtime, interpreter or
  compiler enters the kernel beyond the extension checker `docs/roadmap.md` plans. First-party
  software that runs on the kernel is Wizzy, with exceptions only for minimal runtime shims, host
  tooling, third-party ports and foreign runtimes.
- **D-206** Malformed external input (ring entries, images, firmware tables, filesystem and device
  data) ends in a typed error, never a panic, and `unwrap` and `expect` are denied in `kernel`,
  `wost` and the parsing crates. An internal contradiction that breaks ownership or an unsafe
  precondition fails stopped in every build through `assert!`, `panic!` or `unreachable!`, never
  `debug_assert!`, and an operation that can refuse is `#[must_use]` (D-249, D-356).
- **D-248** A mechanism ships only when a current caller uses it, and the shipped `Channel` is one
  opaque bootstrap identity. Test weights, fault injection, observers and the writes that feed them
  compile only under the `selftest` feature, so test code never widens the shipped API (D-290).
- **D-366** Bedrock owns kernel mechanisms, `wost`, hardware drivers, the kernel ABI and diagnostic
  boot images; Realm owns the operating environment, platform semantics, Linux adapters, Wizzy
  services, shell, desktop, launch policy and product images; Ink owns the language, compiler and
  runtime. Each project builds from its own committed inputs, and crate names, `wizard-platform-v1`,
  `x86_64-unknown-wizard` and wire identifiers change only by an ABI decision.
- **D-741** Bedrock is Rust end to end: the kernel, `wost`, drivers and every ring 3 program Bedrock
  ships, witnesses included, are Rust, and no Bedrock build, test or plan needs a Wizzy toolchain.
  The roadmap plans no Wizzy software, and ring 3 witnesses stay Rust rather than giving way to
  another language (amends D-183's second sentence).
- **D-742** Bedrock owns everything needed to boot, run Linux in a world and be tested: the kernel,
  `wost`, drivers, the kernel ABI, its Rust ring 3 base, the machinery that boots and clones a stock
  Linux in a world, a small tool that manages worlds, and a reference image. Hardware Bedrock does
  not drive natively reaches that Linux by passthrough. Realm is a separate Linux distribution that
  neither manages nor depends on Bedrock, and Bedrock runs it as it runs any Linux; Bedrock's docs
  name neither Realm nor Ink as an owner of anything. ABI identifiers still change only by an ABI
  decision (amends D-366).
- **D-743** Only Bedrock's world manager creates, starts, stops, clones and kills worlds. It is a
  Rust program in the root world, outside every Linux world, and its authority is the world handles
  it holds; no Linux world is handed one. Whoever holds a world's handle can freeze, copy or kill
  it, so that power stays off a guest kernel the proofs do not cover, as Qubes' dom0, Xen's control
  domain and Genode's parent keep it off their guests.
- **D-744** The first target is a screenless server. The world manager starts and stops worlds on
  demand at the order of one control system fixed at install, which proves itself with a key, and
  takes orders from nothing else, so no other machine on the network can start or stop a world. Who
  draws the screen and owns input is decided when the laptop comes up.
- **D-745** A tenant's world reaches only its own network. It holds no channel to the world manager
  or to another world, and its Linux sees only the virtual devices Bedrock serves it, because a
  channel out would make that guest a second manager.
- **D-876** The root supervisor handles Phase 7's local world lifecycle through its bootstrap
  capability. It creates the worlds for the witnesses, starts their programs, observes their
  exits and reclaims their arenas. Phase 12's box lifecycle provides the first caller for
  the separate root world manager in D-743 and D-744.
- **D-746** The reference image of D-742 is a small Linux that runs standard container images,
  because boot time and snapshot size set how fast a world starts and how many fit on a machine.
- **D-747** A tenant's world starts as a copy-on-write copy of a booted, frozen box rather than a
  fresh boot, so a start costs a clone and a world pays only for the memory it changes. Each copy
  gets fresh randomness, and its Linux is told through a virtual machine generation identifier to
  reseed, so no two copies share secrets. Copies for different owners share only the untouched
  frozen image, read-only.
- **D-748** Storage reused from another world reads as zeros to its new owner until the owner writes
  it, whatever the store keeps underneath, as memory frames already do (D-497), because a block
  handed on unzeroed leaks the last tenant's data.

## Boot

- **D-03** The kernel boots UEFI-only through the vendored Limine in `boot/limine/`, because Limine
  hands over long mode, the higher-half load, the memory map, the framebuffer and modules
  identically on QEMU, VMware and hardware. It requests base revision 4, which puts ACPI tables and
  reserved regions in the direct map, and treats an unknown memory-map kind as reserved (D-42);
  there is no BIOS path and no bootloader of our own (D-219).
- **D-92** The boot thread moves to its own guarded stack through `task::continue_on_stack` as soon
  as the tables are live, and the double-fault handler runs on its own guarded IST1 stack (D-89),
  because a stack inside the large-page direct map cannot be guarded. Every kernel stack has an
  unmapped page beneath it, made only by `AddressSpace::map_stack` and
  `AddressSpace::map_pinned_stack`.
- **D-224** `libs/memory-map` accepts 1 to 128 regions and refuses a larger map whole, so the
  allocator and page tables are never built from a truncated map. A query consults every region
  holding the cursor and refuses wherever an unadmitted kind overlaps, so an overlapping or unsorted
  firmware map cannot change a verdict by its order (D-241).
- **D-468** The bootloader's memory map and direct-map offset reach the kernel as one `BootMemory`,
  minted once by `wost::boot` and neither `Copy` nor `Clone`. `EarlyFirmwareMemory` borrows it and
  `mm::init` consumes it, so a `MemoryMap` a safe caller builds starts no allocator and opens no
  firmware memory (D-64, D-251).

## CPU, traps and protections

- **D-12** Protections are on from the first boot: W^X for every mapping, NX, SMEP, SMAP, UMIP and
  `CR0.WP` and a guard page under every stack, because retrofitted mitigations end up with
  exceptions. They are enabled after the IDT is installed and read back, so a bad bootloader
  mapping becomes a reported fault (D-32, D-186), and `map_range`, the path under every dynamic
  mapping door, refuses a writable executable flag set before it touches a table (D-376).
- **D-29** Interrupt entry is hand-written assembly in `wost`, generated stubs that normalise the
  frame and a common tail that calls a Rust dispatcher, not nightly's `abi_x86_interrupt`, so the
  kernel stays on stable.
- **D-31** A fault taken in ring 0 is a kernel bug: it panics with the vector, error code, `RIP`,
  `CS`, `RFLAGS` and `RSP` and nothing is retried, while a breakpoint resumes. A trap handler
  never logs, because the interrupted code may hold the console lock; it records a number that the
  idle thread reports (D-122).
- **D-33** The local APIC runs in x2APIC mode only, through MSRs with no device page. Takeover
  software-enables the APIC before unmasking its error entry, masks and reads back every LVT entry
  it knows, and leaves an advertised entry beyond those as firmware set it (D-375, D-455), and the
  SVR must read back as the typed spurious
  encoding before readiness is published (D-257).
- **D-55** `wost` keeps a trap-depth count that follows each thread, and the heap refuses to run
  while it is non-zero, so nothing allocates in a handler that may have interrupted the allocator.
- **D-81** Trap entry has FRED's shape without FRED: the kernel dispatches on a `TrapCause` decoded
  by `libs/trap-cause` and handlers see an opaque frame. Enhanced IBRS is enabled at boot, because
  the return path is costly to change once mature.
- **D-82** Extended state is saved eagerly, never lazily, into a per-slot area sized at boot from
  `CPUID.0DH`, with `XSAVEC` where present and `XSAVE` otherwise, beside `CR3` and `RSP0` on every
  switch (D-108). `XCR0` enables the x87, SSE and AVX components the processor has, with x87 and SSE
  required (D-456), a fresh slot holds the
  architectural zero image, and process construction and the final ring-3 crossing ask one live
  predicate of `CR4.OSXSAVE` and `XCR0` (D-270); the kernel is built `+soft-float`.
- **D-460** Boot establishes its control state after the IDT loads instead of inheriting it:
  `CR0.NE` and `CR4.MCE` set, `CR0.EM` and `CR4.TSD`, `DE`, `PCE` and `FSGSBASE` clear and `RFLAGS`
  reset, each read back. Every bit the kernel does not own stays as the bootloader set it. Each
  thread switch reloads the data selectors, so one program's selector never reaches the next.
- **D-471** Boot sets `CR4.TSD` and writes zero to `IA32_TSC_AUX` where it exists (amends D-460),
  and process construction refuses while `TSD` reads clear. A world without the raw time right
  must not read the counter, so `RDTSC`, `RDTSCP`, `TPAUSE` and `UMWAIT` fault in ring 3 and the
  thread is retired. A trapped read is refused, never emulated, because an emulated read costs a
  kernel entry per call where a value on a clock page costs a load.
  `RDPID` cannot be trapped, so it reads a zero `IA32_TSC_AUX`.
- **D-91** `libs/x86-cpuid` decodes `IA32_ARCH_CAPABILITIES` and decides the speculation posture,
  and `wost` keeps only the `cpuid` and MSR reads; an absent capability word is never read as
  immunity.
- **D-465** Where the processor enumerates IBPB, `task::prepare` issues it on every change of user
  root, with no per-process opt-in, because worlds are mutually hostile by default and a selective
  barrier would make isolation a policy setting. Kernel-only threads do not count as a root, and a
  released root is forgotten so a recycled root frame is a new space.
- **D-96** Ring 3 enters the kernel through one DPL-3 interrupt gate at vector `0x80`, not
  `syscall`, which would need `swapgs` and a per-CPU block. `EFER.SCE` and `IA32_SYSENTER_CS` are
  cleared and `enter_user` refuses while either is set (D-139); `enter_user` walks every
  precondition and zeroes the general registers on the way out.
- **D-475** `task::enter_user` puts the program's argument in `rdi` and zeroes every other general
  register (amends D-96).
- **D-97** `copy_from_user` and `copy_to_user` are the only code that opens the SMAP window, for one
  copy. Each walks every page and requires effective `USER` permission before the window opens
  (D-279), checks ranges by comparison with the user limit, and recovers a fault inside its assembly
  at a linker fixup carried as an opaque target that only the trap adapter writes (D-120, D-252);
  every trap entry executes `clac` when SMAP is on (D-101).
- **D-98** The return to ring 3 executes `VERW` unless `IA32_ARCH_CAPABILITIES` reports
  immunity to every flaw it clears (MDS, TAA or no TSX, the MMIO stale-data classes and RFDS), on
  the first entry and on every return (D-101, D-457); an unreadable capability word never counts as
  immune.
- **D-102** A fault taken from ring 3, judged by the pushed `CS`, retires the faulting thread and
  the machine continues; a double fault, machine check or NMI stays terminal.
- **D-193** Ring 3 opens only when NX is enabled and read back, the clock is calibrated, the boot
  thread runs on a guarded stack, the service worker exists and extended state is isolated. Process
  construction checks each before allocating and returns a typed refusal, and the boot otherwise
  continues with diagnostics only (D-201, D-203).
- **D-467** Ring 3 also opens only once the kernel's random generator holds 256 credited bits
  (amends D-193), so no program runs before randomness can be served to it. Only 64-bit `RDSEED`
  is credited, and `RDRAND` only on a processor without `RDSEED`, because `RDRAND` is a conditioned
  generator's output rather than a seed and the 16-bit and 32-bit `RDSEED` forms can report success
  with a zero value.
  The boot log names the source.
- **D-205** The MADT inventory keeps at most sixteen I/O APICs and refuses a larger one whole. A
  window's version register must read 0x11 to 0x20 with at most 240 entries before any write
  (D-350), an entry is masked by writing and reading back the inert low word before its destination
  is touched (D-276), and every line stays masked and the keyboard is polled (D-372).
- **D-250** Ring 3 runs with the kernel higher half in its tables only for an affirmative `RDCL_NO`
  or the exact QEMU TCG hypervisor tuple, decided once in `libs/x86-cpuid`. Otherwise it enters only
  through a KPTI pair: a full root and a stripped root that shares the user subtrees and maps only a
  linker-bounded entry enclave; entry assembly loads the full root before any Rust, exit assembly
  loads the stripped root after the last secret access and a stack scrub, PCID stays off, and one
  `AddressSpace` owns both roots and returns them together when it is reclaimed (D-407).
- **D-251** Permission that depends on hardware state is a non-`Copy`, non-`Clone` token minted only
  from a fresh observation of that exact device: `ControllerStopped` after `CC.EN = 0` and `CSTS.RDY
  = 0`, `ExternalControllersMasked` after the I/O APICs are masked, `EoiToken` after the live ISR
  bit is latched and `DisarmedTimer` after a zero count (D-267), so a caller cannot restate the
  conclusion.
- **D-277** `libs/x86-apic` owns the only assignable-vector type, which excludes vectors 0 to 31 and
  the remapped 8259 range, and `kernel/src/arch/x86_64/vector.rs` holds the only production
  assignment; IDT, local APIC and I/O APIC programming take those typed values.
- **D-289** Common trap entry loads `KERNEL_DATA` into `SS` before entering Rust, because a
  privilege-changing interrupt leaves `SS` null and a context switched to from the trap would
  inherit it.
- **D-368** Every return to ring 3 is validated immediately before the common `iretq`: exact user
  selectors, an executable `RIP` and an `RSP` in the user half, and `RFLAGS` with `NT`, `VM`, `IOPL`
  and reserved bits clear. A refused return retires that program and is never attempted, because a
  faulting `iretq` is charged to ring 0.
- **D-426** Every GDT code and data descriptor is written with its accessed bit set, so the
  processor never writes a descriptor table that the stripped root maps read-only.
- **D-570** Each processor's GDT, TSS, paired-root route, transition stack and fault stacks live in
  an entry area at a fixed window plus 128 KiB per processor, mapped from frames allocated at
  bring-up and never unmapped, rather than in static arrays sized for a maximum processor count.
  `IA32_GS_BASE` names the area in ring 0 and is zero in ring 3, with `swapgs` and `lfence` on
  entry from ring 3 and `swapgs` just before `iretq` on return. A stripped root copies the areas
  that exist when it is built, so the first one closes the set (amends D-92 and D-250).
- **D-571** The NMI, double-fault and machine-check vectors run on IST2, IST1 and IST3 of their
  processor's area, decide `GS` by reading `IA32_GS_BASE` instead of the pushed `CS`, and never
  resume, so a half-swapped `GS` is never returned to. Only the transition stack is scrubbed on a
  paired entry and exit, because nothing that pushes onto a fault stack resumes ring 3.
- **D-573** Other processors start through Limine's MP request with x2APIC, only those the MADT
  also lists, and on a processor that is not immune to MDS-class leaks only thread zero of each
  core. Each copies the boot processor's PAT, control state, protections, extended state and
  speculation controls, refusing any difference, then parks with interrupts off until the scheduler
  can run threads on it. The online set closes when the first user root is built.
- **D-574** A panic sends an NMI to every other online processor by APIC ID, never the all-but-self
  shorthand, and forces locks only after every one acknowledged within a bounded poll; an NMI
  during a panic is a stop that never resumes (amends D-34).
- **D-575** The gate's release self-test and shipped boot run on two QEMU processors and require
  the `processors` boot record to count both, the debug self-test and the degraded boots run on
  one, and the VMware machines have four virtual CPUs.
- **D-576** Page-table entries are atomic words. A shootdown takes one global generation, sends a
  fixed vector by APIC ID to every other online processor for a kernel-half change and to the
  processors whose published root is the space's for a user-half one, and each target answers
  with a whole flush, so a `Flush` completes when every target recorded its generation. One
  generation and a published root suffice while PCID is off; per-space generations and slots come
  with PCID (U8).
- **D-780** The IPC benchmark can use one pin publication slot per processor. The pin guard
  admits one pin on that processor and keeps the processor fixed. A pin publishes the world
  node and generation to its slot, then rechecks the state and generation before borrowing
  the record. Teardown publishes Closed and waits for no slot to name that generation. It
  needs no interrupt from a processor with an unrelated pin. The slot survives world reuse
  and clears after the record hold drops. These loads and stores are sequentially consistent.
  The shared count remains the shipped path pending comparison.
- **D-781** The other IPC benchmark variant waits for quiescence. Each processor publishes an
  odd sequence before checking admission and the generation, and the next even sequence after
  dropping the record hold. A closed world takes one snapshot. An even observation is already
  quiescent, and a changed sequence proves that an observed pin ended. The sequence does not
  wrap. Teardown may wait for an unrelated pin that was active at the snapshot, and later
  traffic cannot extend that wait. This exchanges the named publication in D-780 for a
  processor sequence. It uses the same pin guard and sequentially consistent publication.
- **D-782** The kernel uses D-780's publication slots for world pins. In the four-processor
  comparison the two per-processor protocols had similar three-sender throughput. Publication
  slots let teardown wait only for pins that name the closing world and generation. The shared
  count and quiescent protocol are available in the IPC benchmark.
- **D-783** Paired roots use PCID where the processor also supports INVPCID. The six tag pairs
  per processor publish non-repeating space identities before the first flushing load. A user
  clear queues both tags wherever the identity is retained, and waits for those processors'
  acknowledgements. Kernel clears flush every context. Queuing tag masks keeps the global
  acknowledgement counter and needs no per-space generation, allocation or reverse map
  (amends D-250 and D-576).
- **D-887** A processor's idle task keeps the user root it finds loaded, so a thread that blocks
  and wakes on the same processor resumes without a `CR3` load. The switch to the idle task
  leaves the root published, and every flush for the space still reaches the processor. No
  binding pins a kept root. A reclaim queues a return on each processor that publishes the root
  and waits before any table goes back, world teardown recalls every kept root before its arena
  dissolves, and a switch from the idle task loads the kernel root before the publication
  changes. Every other kernel thread still loads the kernel root, because self-tests read
  user-half mappings of the kernel root. A task that borrows is bound to no space and is refused
  every user copy and ring 3 entry. A PCID for unpaired roots would also avoid the flush, but it
  needs a processor with PCID and the same lifetime rule. On a quiet QEMU host the fenced
  82574L sample fell from a median of 180 ms to 167 ms over sixteen samples a side, against 160
  ms and 157 ms for the in-kernel executor (amends D-783).
- **D-577** A direct-map upgrade to writable sends no shootdown; a write through the stale entry
  faults and the kernel's fault path resumes it when the live leaf is writable. A wait for a
  shootdown happens only with interrupts on and no spin lock held, and a drop that cannot wait
  refuses by panic, never by releasing a frame or table early.
- **D-578** The local APIC's lifecycle and EOI claim are per processor. A parked processor
  configures its own APIC with the boot vectors, timer masked, and halts with interrupts on, so it
  answers kernel-half shootdowns; it never loads a user root.
- **D-580** A thread is an object of its world: its kernel record sits in the world's thread pool
  and its switch record and kernel stack are nine of that world's arena frames, so the arena
  reservation is the only thread limit (amends D-532). The stack window's page tables are built at
  boot for as many slots as managed memory could fill, so mapping a stack takes no kernel frame. The
  boot thread keeps a static record, because it runs before any arena.
- **D-581** Every lock is dropped before a switch. An `on_cpu` flag in the switch record, set by
  the claim that picks a thread and cleared by the next thread on that processor after the
  switch, guards the record and the stack: no claim, binding, retirement or release succeeds while
  it is set, and a waker places a claimed thread only once it is clear (amends D-532).
- **D-582** Each thread has one `libs/wake-state` word. A waiter registers under its wait list's
  lock and blocks under its run queue's lock only if no claim came first; a claim names the wait
  sequence it unlinked. Wait lists, run queues, sleeper lists and the reaper's list link threads
  by world, index and generation through their records.
- **D-583** Run queues and idle threads are per processor. The scheduler's locks take their rank
  with no token (`lock_ranked`), because trap code takes them and leaf locks nest under them; the
  rank word orders them, and a switch or flush wait under any spin lock still panics.
- **D-584** The reaper reclaims every exited thread, kernel or process, once its word is dead and
  `on_cpu` is clear: it runs the process's teardown first, then frees the record and unmaps the
  stack, and returns the stack's frames and window slot only when the unmap's shootdown has
  completed, waiting outside the kernel's space lock.
- **D-585** Every admitted processor schedules. A new or woken thread goes to its last processor
  if idle, else the lowest idle one, else its last (`wake_state::wake_target`), and a remote target
  gets the reschedule vector whether idle or not, since a busy processor may have no alarm armed.
  An idle processor steals from the queue with the most ready threads, taking only one off every
  processor, with one run-queue lock held at a time. Another processor's APIC timer counts at the
  rate the clock owner measured.
- **D-586** A started processor turns interrupts on only after it sees its own admission, and one
  never admitted waits with them off and no deadline, so it is never half in the online set.
- **D-587** The `ran` boot record counts the processors that ran a thread other than their idle
  one, reported by the service worker because a switch cannot log (D-588), and again before the
  self-test verdict and the settled fact; the gate requires every processor of the two-processor
  self-test and shipped boots to have run one (amends D-575).
- **D-588** The idle thread takes no thread lock and never logs: it runs only when nothing else
  can, so a lock it held while preempted would wait for good while its waiters spin. It wakes the
  service worker, which logs the reports calls and switches leave behind.
- **D-589** A thread's slice is timed from the end of the scheduling decision that hands it the
  processor, not from the moment the decision began, and its alarm is armed from then. A decision
  slower than what is left of the arriving thread's slice, as in a debug kernel on a loaded host,
  would otherwise bill that thread for the decision and preempt it before it ran, every time.
- **D-594** Teardown stops a world's threads through a list that links them in their records, its
  head in the world record at the reaper's rank (amends D-547): it claims each waiting thread's
  wait and places it, and waits until the world's thread pool is empty, because the records and
  stacks are frames of the arena it dissolves. A thread joins at creation and leaves when the
  reaper frees its record, and rejoins if that removal is refused.
- **D-595** A run queue reaches its threads through holds of their records and worlds, cloned
  without a lock, never through the registry: queue links in both directions, sleeper links, the
  running thread and the idle thread. A link is dropped when its thread leaves the list, so a hold
  never outlives the thread's time on a queue, a sleeper list or a processor, and teardown, which
  already waits for the world's thread pool to empty, waits for nothing new. The queue keeps the
  weighted average vruntime as running sums (`eevdf::Load`, Linux's `avg_vruntime`), so only the
  pick walks the queue; sleepers stay in deadline order, so the alarm and the wake-up read the
  head (amends D-582).
- **D-596** A steal is one move with interrupts off, from the take off the busy queue to the place
  on the thief's, still under one run-queue lock at a time (amends D-585). Between the two locks an
  interrupt could switch the idle thread out holding a thread on no queue, for as long as other work
  kept that processor busy. Taking both queue locks in processor order would also close it, but the
  rank word allows one lock of a rank, and every path that assumes one queue lock would need review.
- **D-597** The boot processor's idle thread is made with the boot thread's record, and boot stops
  if it cannot be, so every processor that schedules has an idle thread and a blocking or exiting
  thread always has one to switch to. A blocker halting in place when nothing else could run kept a
  second wake path that only a failed idle thread reached, and a claim from another processor never
  ended its halt.
- **D-598** A pass with interrupts off handles at most 16 threads where one world's thread count
  would set its length: a decision places at most 16 due sleepers and arms its alarm at once for
  the rest, and a world's teardown claims its waiting threads in batches with interrupts on between
  them, a batch whose first member left the list ending that round's walk for the next round to
  redo (amends D-594). Holding interrupts off for a whole list let a hostile world's sleepers or
  kill delay every other world's timer on that processor.
- **D-599** D-598 caps only those two passes. The pick still walks every queued thread on its
  processor, a sleeper's insert walks past every sleeper due no later, its unlink walks the sleeper
  list, each under the run-queue lock with interrupts off, and a wake of a wait list empties it
  under that list's lock. The pick and the sleeper list stay linear in one processor's threads
  until ordered structures replace them (amends D-598).
- **D-810** The ready FIFO counts adjacent deadline inversions at insertion and removal. With
  none, the first eligible queued thread has the earliest eligible deadline (amends D-599).
  This keeps FIFO ties, the steal order and direct holds without a second index. An unordered
  queue still needs the full pick. Sleepers and waiters keep both neighbours in their records,
  so a timeout or cancellation can unlink without searching either list.
- **D-812** The thread returning from a processor crosses the ready list's strictly later
  deadline suffix (amends D-810). Small variations in slice duration can otherwise keep an
  entire busy queue disordered. The insertion splits only an ordered pair, so it adds no
  inversion. Arrivals still append in constant time to keep a batch of wakes from searching
  the list once per wake. Steals take the first off-processor thread in this order.
- **D-1133** The current task, the trap depth and the held ranks lie in the entry page, and each is
  read in one load through `GS`. A thread asks for them with interrupts on. When the address of the
  processor's block came first, a thread that was moved between the two loads read the state of the
  processor it had left, which could end a correct program without a record or panic the kernel over
  a lock nobody held wrongly. Turning interrupts off around each read would add work to every kernel
  call. A stripped root maps the page, so it shows the address of a task record beside the block's.
  Amends D-560 (the held-rank word is no longer in the block).

## Memory

- **D-43** The frame allocator splits mechanism from policy: `wost::mm` owns `Frame`, `Segment` and
  the lock, and `libs/frame-space` owns the bitmap search. Only memory the bootloader marks usable
  is managed, and releasing a foreign or free frame is a visible refusal.
- **D-44** Memory that user space, DMA or a device can modify has its own type, `mm::USegment`, that
  admits only plain-data copies; `map_user` takes only a `USegment` and `map_owned` refuses `USER`
  (D-107). A `USegment` is zeroed before its frames return on every drop path, a run whose clear
  refuses is withheld, and a refused `map_user` returns it unchanged (D-331), so ring-3 bytes never
  reach the free pool.
- **D-469** A `USegment` is made only by `USegment::zeroed`, which zeroes the run it consumes, and
  the kernel writes a program's bytes through it before mapping. Zeroing at the conversion, rather
  than trusting each caller or zeroing every freed frame, keeps one place that proves ring 3 sees no
  earlier owner's bytes (amends D-44).
- **D-470** The cache colour count is the L2's page colours from `CPUID` leaf 4, bounded by the
  last-level cache's, rounded down to a power of two and capped at 64 (`libs/x86-cpuid`). A sliced
  last-level cache reports sets across every slice, and the slice hash consumes some of those set
  bits, so colouring by them is unsound; the private L2 is unsliced. Without an L2 there is one
  colour.
- **D-45** `activate` is safe: it walks the candidate tables for its own code, stack and direct map
  before writing `CR3`, and the kernel keeps the address space so mappings can be added to a live
  space, where a present entry is never rewritten (D-86, D-458). Activation refuses while
  `EFER.NXE` is clear, where a higher-half top-level entry is user-accessible, or where a
  framebuffer or firmware byte handed out at boot is not direct-mapped (D-458). The direct map
  covers memory only, in whole pages for framebuffer and firmware regions, at the bootloader's
  offset with 2 MiB pages, and the image is mapped by linker-symbol
  class so no page is writable and executable.
- **D-476** Every managed frame has one 8-byte record naming its owner (free, kernel, page table,
  device, or one arena with the frame's kind) and whether it is writable or sealed, in one table
  carved from managed memory at `mm::init`. The record carries no reference count or owner list:
  an arena's frames are exactly those whose record names it, so the invariant stays per frame and
  teardown finds them by a bounded scan (amends D-43).
- **D-477** Usable memory is direct-mapped with one 4 KiB leaf per frame and every direct-map leaf
  is non-executable, so sealing a frame rewrites one leaf that every root shares and the image has
  no executable alias. The page-table cost is one table frame per 2 MiB of usable memory (amends
  D-45).
- **D-478** A sealed frame is read-only in every mapping, the direct map included, and has no
  unseal: it becomes writable only by being released, record first, then leaf, then zeroing.
  Executable user memory is mapped only from a `SealedSegment`. Each direct-map change returns a
  `paging::Flush`, the one token Phase 8's shootdown completes (amends D-12).
- **D-479** An arena is a per-colour reservation, not a set of donated frames. The unused
  reservations of each colour never exceed that colour's free frames, kernel allocations take only
  unreserved frames, and an operation earmarks before it takes, so a reserved frame can always be
  taken and a refused request changes nothing. Huge-page and contiguous needs are reserved
  physically when they arrive.
- **D-495** `USegment::seal` and `ArenaFrame::seal` return an `mm::Sealing` that yields the
  `SealedSegment` or `SealedFrame` only once the seal's own flush has completed, and until then can
  only be read (amends D-478). The caller merges the seal's flush into its own, so a memory object
  seals every page under its object lock, waits once after the lock and finishes each page. A seal
  that waited before returning would wait under that spin lock.
- **D-904** Amend D-495 to seal arena frames in batches of eight. Keep the
  batch on the kernel stack. Update every leaf and invalidate locally before
  issuing one kernel shootdown for the batch. A pending frame allows only
  read access until its own batch and all prior mapping barriers complete.
  The merged wait covers the union of processors at the latest generation.
- **D-496** Nothing under the kernel space's spin lock waits for a shootdown (amends D-577). A
  mapping links every table it needs before it writes a leaf, so a refusal leaves empty tables in
  the space until reclaim and has no leaf to clear; `map_stack` checks the guard before it maps;
  and `unmap_device` returns a `RetiringDevice` whose range the ledger keeps until the caller waits
  after the lock and releases it. Returning each operation's `Flush` with its frames instead would
  keep rollback but make every map path carry a pending free, and a kernel space behind a sleeping
  lock would let these paths wait but put a block under every kernel mapping.
- **D-497** Every frame is zeroed before it returns to the free pool, and `mm::init` zeroes all
  managed memory before seeding, so a free frame always holds zeros and no allocation path zeroes
  (amends D-44 and D-469). A frame then holds only zeros at each crossing, free included, as the
  Zero on crossing statement says. `USegment::zeroed` and `DmaSegment::zeroed`, the only ways to
  make memory ring 3 or a device reaches, still zero the run they take, since the kernel may have
  written it. Zeroing on allocation instead would leave kernel and table bytes in free frames, and
  a dirty bit per frame would add state to every record for a cost this pays once per free.
- **D-847** One dissolver at a time scrubs a dying arena's bounded surrendered prefix outside
  the allocator lock. The frames remain charged and their links stay intact throughout the scrub.
  The allocator lock covers publishing the scrubbed frames as free and their accounting credits,
  so the scrub need not mask interrupts or block other processors' allocations (D-497, D-525).
- **D-520** A kernel object lives in a slot of an object page, and a reference to it held by
  kernel code is a counted `Hold` rather than a lifetime: a slot with borrows cannot be removed or
  reached mutably, a page with borrows cannot close, and `pool::dissolve` refuses while any object
  page of the arena is open. Frame tokens kept in arena memory therefore return through their
  pages before an arena dissolves, so no safe caller can reclaim a frame a hold still reaches.
- **D-525** An arena counts its outstanding frame tokens, and `pool::dissolve` refuses while any
  token or earmark of it is outstanding (amends D-520, which counted only object pages). A token
  ends by release, which zeroes and credits its frame, or by `surrender`, which only lowers the
  count and leaves the frame charged for dissolve's budgeted scan. Teardown therefore visits each
  token once in constant time, and no safe caller can write a frame after it is reclaimed.
- **D-521** Each pool keeps its pages in its own radix directory of 64-way nodes held in object
  pages, growing in depth with its highest ordinal, rather than in one directory per world: a pool
  of one page needs no node frame, and a directory node holds typed page tokens.
- **D-522** A pool earmarks, for every object an operation may create, one page frame and one
  frame per directory level, takes the frames it needs before its leaf lock and releases the rest.
  The earmark is then exact under any interleaving, at the cost of refusing a creation that a free
  slot could hold when fewer than five frames of reservation remain.
- **D-523** A pool keeps one empty page and closes every other page that empties; the closed
  ordinal keeps the least generation above every one its page issued, and an ordinal whose page
  retired a slot is never reused, so one churning object cannot spend a pool's ordinals.
- **D-524** The world registry holds, per arena node, the record pool of that node's world, so the
  record lives in the world's own arena and is reached by its `Local`; a `NodeRef`'s generation is
  the arena node's generation.
- **D-47** The kernel heap takes frames from the frame allocator and addresses them through the
  direct map: a slab allocator in `libs/slab-layout` with eight classes from 16 to 2048 bytes, whole
  frames above that, and slab frames never returned.
- **D-64** There is no general safe physical read: `EarlyFirmwareMemory` and `FirmwareMemory` copy
  only from ACPI reclaimable and NVS regions, the ACPI reader bounds each table's length, and the
  ACPI parsers validate length, checksum and the whole entry stream first.
- **D-83** Page-table bits 62:59 are reserved and unused, and user pointers are range-checked
  against the user limit, never by shifting, so protection keys, LAM and five-level paging stay
  open.
- **D-87** No mapping call takes a bare physical address: `map_owned` consumes allocator frames,
  `map_boot` takes a `BootRegion` that the boot map covers, and `map_device` takes an admitted
  device range.
- **D-88** `unmap` returns a token that owns the frames until the TLB is flushed, so frames cannot
  return while a stale translation may exist; ownership is PTE software bit 9, ranges are
  preflighted and large pages are never split.
- **D-104** A user address space shares the kernel half by copying the top-level entries. Activation
  reserves the top-level table covering the whole device window and afterwards no new higher-half
  top-level table is made, so every user root shares one topology; root comparison ignores only
  `ACCESSED` (D-281).
- **D-185** `map_shared` keeps the `Shared` allocation alive in the `AddressSpace`, and `map_range`
  preflights the whole range and refuses it before any write unless every target is absent
  (D-458). The user and shared doors stay below the user ceiling in every space.
- **D-189** The running kernel address space is private to `kernel::mem`, which exports operations
  and never the `AddressSpace`, so a safe caller cannot reclaim tables the CPU is walking.
- **D-214** A stack address held by hardware comes from a pinned stack that only the active space
  maps and `unmap` refuses to overlap. A stack top is never stored as an integer: each TSS or switch
  write borrows a `KernelStackTop` from its retained identity and re-walks every leaf in the loaded
  `CR3` just before use (D-253, D-259).
- **D-243** Releasing an address space takes the linear `Bound` token its binding returned and
  yields `Released`, and an address space mints one `Binding` for one process lifetime (D-280), so
  no caller holds a release token beside something that can still install the root. `map_boot`
  refuses `USER`, because a boot region proves only that firmware described the bytes.
- **D-245** Cleanup refusals are typed and keep the authority to retry: ledgers never drop an entry,
  a zombie keeps its token and remaining mappings, `AddressSpace::Drop` never reclaims, a refused
  device retirement stays a linear owner in a bounded quarantine (D-285), and a `...Failure` wrapper
  that carries authority is `#[must_use]` (D-323). Kernel stacks are 32 KiB; the storage candidate
  runs as sibling stages so one stage frame sits on the boot stack at a time, and a deep path is
  restructured rather than given a bigger stack (D-359).
- **D-261** Every page-table entry access goes through one private `EntrySlot`; clearing a possibly
  cached entry walks the current `CR3` and executes `invlpg` only if the walk reaches that same
  slot, and `GLOBAL` is never admitted.
- **D-283** Every RAM mapping keeps the direct map's write-back type: the shared, owned and user
  doors refuse cache flags and `map_boot` uses the type the direct map gives its range (D-349),
  because conflicting memory types across aliases are undefined.
- **D-348** User mappings end at `USER_MAPPING_END`, one page below `USER_END`, in
  `AddressSpace::may_reach` and the loader, because an instruction on the last canonical page would
  push a non-canonical return address.
- **D-512** `memory_object::place` takes the caller's random words, one per counter value from the
  counter it is given, rather than calling `entropy::derive`, because a proven crate calls only
  verified code and `entropy` is not proven. The caller derives `PLACEMENT_SAMPLES` words before
  the call, so a placement costs that many derivations, not one per sample tried. Proving `entropy`,
  or one call per sample with the counter and loop in the kernel, would keep the lazy draw at the
  cost of a ChaCha and BLAKE2s proof or of unverified placement logic.

## Scheduling, locks and time

- **D-880** The self-test compares closed CPU service with service projected through
  the current payer's open interval. Each processor publishes a sequence-tagged
  observation for two generation-tagged sibling subtrees. Unstable samples and samples
  after clock revocation are discarded. Selection and alarm policy stay in the existing
  scheduler.

- **D-857** Amend D-815. Moving work takes the inactive payer's positive lead over the
  source floor and the lead of each inactive branch on its path. The destination adds those
  leads after clamping its own keys. Copying the lead charged it twice. Leaving it behind
  rewarded migration. A processor with no competing work advances its floor by at most the
  cost of the turn, so a trip through an idle queue cannot erase a lead. Billing stays on
  the processor that ran the work. A move takes one queue lock at a time.

- **D-846** A single atomic clock word retains the greatest observed time and a revocation bit.
  An observation concurrent with revocation cannot advance the frozen clock, and a counter below
  its calibration origin revokes it at the last served reading. Wrapping that subtraction turned
  a counter reset or offset error into centuries of elapsed time and could expire a hardware
  operation immediately. A detecting processor notifies the clock owner, whose reschedule
  replaces any old alarm and keeps a periodic recovery alarm even while idle; otherwise a remote
  revocation could leave private scheduler time frozen. A 64-bit counter wrap is outside the
  supported boot lifetime.
- **D-838** File admission samples the payer immediately before inserting the request, with local
  interrupts disabled through the insertion. A cancellation on another processor concurrent
  with admission may order after that sample; work already admitted keeps the sampled payer.
  The allocation of a missing queue page happens before this interval, so preemption during
  allocation cannot carry stale payer authority into a later request.
- **D-837** If a departing thread exhausts the bounded batch of expired loans, it dispatches the
  idle thread and immediately revisits the service tree. With no calibrated clock, it instead
  drains expired candidates until it finds a valid one, since no alarm may wake idle. Dispatching
  the last expired candidate after moving it to its home account could bypass a less-served subtree.
- **D-830** A file request holds the payer at admission, including a synchronous loan's root,
  until cancellation or completion. The ready index groups owner FIFO heads by payer and rotates
  owners sharing one payer. The worker charges that held generation for CPU and device service,
  including work finishing after the caller exits. A head leaves the index before its hold is
  dropped, so teardown cannot recycle an account while queued work still names it.
- **D-825** A synchronous handoff places the receiver with the caller's entity and lag, then
  selects through the service tree. Directly dispatching the receiver let repeated calls bypass
  a less-served sibling subtree. When the caller's subtree wins, its receiver remains eligible
  for the same dispatch.
- **D-826** A loan records its chain depth and checks every intervening call generation and
  inherited loan at dispatch and charge. Checking only the endpoints allowed a cancelled middle
  call to keep charging the root. Chains are limited to 16 synchronous calls, matching the
  world-tree depth budget; a further call returns `LIMIT` before admission. This bounds the
  validation work even for adversarial chains (amends D-756 and D-816).
- **D-815** A processor picks the least served branch at each level, then uses EEVDF within
  the chosen world. Local work competes as one sibling. Flat selection let four threads take
  four times a peer's service. Empty branches retain debt and earn no idle credit. Each CPU
  owns its index so a dispatch never locks a remote tree. Migration carries thread lag only.
  Group storage is allocated before a processor joins.
- **D-816** Charge synchronous service to the live root caller. A handoff starts a loan,
  and a receive reconciles it with the call actually dequeued. A different reader may win
  the message. Validate generations on dispatch and charge. File service switches accounts
  explicitly around a turn. A separate reaper keeps cleanup independent of the file queue.
- **D-15** Scheduling is EEVDF-style virtual deadlines with tickless idle: the policy is pure
  arithmetic in `libs/eevdf` and `kernel/src/thread.rs` is the mechanism (D-53). The idle thread
  sits outside the policy and runs only when nothing else can (D-60), and if the policy ever returns
  nobody while every thread is a candidate the kernel takes the first candidate.
- **D-34** Taking a `SpinLock` clears the interrupt flag and the guard restores the flag it found,
  because a lock shared with a handler otherwise deadlocks on one CPU. Setting the flag or switching
  threads while a spin lock is held panics (D-66); a forgotten guard is an accepted liveness bug
  bounded to that lock, and only the panic path force-releases a lock (D-194).
- **D-36** An invariant TSC with a complete CPUID leaf 0x15 rate is the TSC rate, and only the APIC
  timer is measured against it. Otherwise both rates are measured against the 8254 PIT over 20 ms
  windows on counter 0 and accepted when two windows agree to one part in 64; leaf 0x16 is never a
  rate. The PIT stays claimed as a watchdog only when it was the calibration source, and two
  conclusive disagreements revoke the public clock while scheduling continues on a private epoch
  (D-225, D-459).
- **D-814** Measure both the TSC and local APIC timer against the PIT even when an invariant
  counter has a complete CPUID rate (amends D-36). Measuring one clock only against the other
  cannot establish their scale. Refuse an inconsistent rated TSC and keep the PIT watchdog.
- **D-873** Start-up calibration latches count and status together in PIT mode 0. Reject
  unloaded samples, terminal output or a count that increases. The terminal bit stays high
  through a numerical wrap and distinguishes it from a late poll inside the 20–30 ms window.
  Two consecutive windows must still agree for both measured rates.
- **D-877** The runtime watchdog latches PIT status at both ends. A terminal, unloaded or
  increasing count is inconclusive. A TSC reversal at an expired countdown still disagrees.
  A pending vector with time left on the current countdown leaves its sample alone.
  After revocation, a genuine expiry advances the private scheduler by the measured interval
  or the start-to-terminal lower bound, with a one-tick floor.
- **D-572** The processor that calibrated the clock owns it and its PIT watchdog. The conversion is
  published with Release after the origin and read with Acquire, and revocation is one
  compare-and-swap of a word that carries the last trusted reading, so no reader on any processor
  sees a rate without its origin or a half-made revocation. A processor whose `IA32_TSC_ADJUST`
  differs from the owner's, or whose counter steps backwards against the owner's under a shared
  lock at bring-up, is not brought online (amends D-36).
- **D-51** The context switch is a private naked function in `wost` that saves callee-saved
  registers and swaps stacks; the kernel names threads by slot and never holds a context value, so
  every stack pointer the switch loads came from `wost`.
- **D-52** Kernel thread stacks come from a fixed arena of guarded slots laid out by
  `libs/stack-layout`, and `task::init` walks every stack in the live tables before accepting the
  arena.
- **D-54** Preemption happens at trap exit, after end-of-interrupt, and only when the interrupted
  frame had interrupts enabled; since every spin lock clears that flag, critical sections need no
  preempt count.
- **D-57** The TSC is the clock and the APIC timer is a one-shot alarm armed only for the next slice
  end or sleeper deadline, so an idle kernel takes no timer interrupts; every wake arms it, trap
  context included (D-133). Time is nanoseconds through a multiply and shift in `libs/timebase`.
- **D-61** A `WaitQueue` is a bitmask of thread slots, so a wake from a handler allocates nothing; a
  waiter registers and rechecks under a clear interrupt flag to close the lost-wakeup race.
- **D-62** `ThreadContext` is a zero-sized, non-`Send`, non-`Sync` token that only thread context
  can mint, and every call that may block takes it, so blocking from a trap handler does not
  compile.
- **D-474** A ring 3 entry runs as its thread: after any trap phase, `dispatch` mints a
  `ThreadContext` and calls `on_user_entry` with `UserEntry::{Call, Fault, Interrupted}` and the
  frame as `UserRegisters`, with interrupts on (amends D-466). Calls that allocate, block or spawn
  need thread context, and one exit path for every ring 3 entry replaces the trap-context retire.
  Ring 3 is preempted in that handoff, so `switch_from_trap` serves only ring 0 frames, and the
  frame is validated with interrupts off until `iretq`. Wait queues are slot lists linked under the
  scheduler lock instead of an intrusive `wost` list, which keeps them free of `unsafe`.
- **D-749** Every ring 0 trap phase except NMI, double fault and machine check runs on a guarded
  32 KiB per-processor interrupt stack in the entry area, mapped in the full root only. The handler
  returns a `TrapExit`: the scheduling decision and `prepare` run on the interrupt stack, and the
  naked switch runs afterwards on the interrupted thread's stack at trap depth zero, asserted
  within `EXIT_SWITCH_BOUND`. A thread's stack then holds its deepest kernel path plus a checked
  constant rather than that path plus the deepest handler, two paths that grow independently; a
  larger stack or a shallower handler only moves that limit (D-549). Linux's deferred decision on
  the thread stack was rejected because the decision path is the deep part. Ring 3 trap phases
  switch stacks too, so one rule covers every trap. Amends D-54 (preemption still happens at trap
  exit, now after trap code has left the interrupt stack), D-55 (the trap depth no longer follows a
  thread: it is zero at every switch, and `suspend_trap`, `resume_trap` and `switch_from_trap` are
  gone) and D-474 (`TrapExit::switch` serves only ring 0 frames, in place of `switch_from_trap`).
- **D-466** `wost` mints `ThreadContext` only at boot entry and at thread start, and there is no
  runtime claim (amends D-62). A claim that checked the trap depth let any helper mint a token, so a
  blocking call's safety rested on where it was called from rather than on what it was given.
  Thread entries receive the token and one argument.
- **D-63** `ThreadLock` is the second lock kind, for long work such as console output: it leaves
  interrupts on and refuses trap context and any held `SpinLock`, because the preempted holder could
  then never run.
- **D-70** These rules hold now so that multiprocessor support is a bring-up: no guard lives across
  a context switch, `Relaxed` needs a written justification, handlers never block, and the
  lost-wakeup recheck runs under the queue lock that every waker takes. The handle table promises
  no lowest free handle, the ring no FIFO across submitters, and unmap, close and release no global
  visibility on return.
- **D-85** `SpinLock::lock` borrows the `ThreadContext` mutably for the guard's life, so no blocking
  call or second token lock compiles while it is held; `lock_leaf` is for take, mutate and return
  with no call-out and may nest under a token lock. A leaf-guarded static exposes no closure form
  (D-121, D-430), and the heap never holds its lock while taking a frame.
- **D-560** Every lock names a `libs/lock-order` level as a type parameter (amends D-85 and D-63).
  A token lock compiles only when its level is declared after the token's, and a held-rank word in
  the per-CPU block refuses at run time a spin lock at or below a held rank and any lock under a
  leaf guard, which also holds the top rank. Leaves stay run-time checked rather than token checked
  because trap paths take them with no token in reach. Thread locks keep the same word per thread
  slot, because a preempted holder keeps its lock, and rank below every spin lock.
- **D-99** Everything that follows a thread (`RSP0`, the address-space root, extended state,
  `FS_BASE`) is switched in `task::prepare`, the one function every switch passes through. The root
  is installed from a `Binding` that `AddressSpace::bind` mints only after comparing the higher half
  with the live kernel's (D-106), and `set_thread_base` refuses a value outside user space (D-118).
- **D-152** Monotonic time is a read-only page mapped into every program, with a write-once
  constants region and a seqlocked clock region whose `mode` word permits its use, so a program
  converts `rdtsc` without a trap (D-166). It is global until Phase 7 replaces ambient time with
  per-world clock modes.
- **D-472** The time page no longer publishes a counter conversion (amends D-152): its clock region
  stays zero, so its mode reads none and a program asks with `Uptime`. With `CR4.TSD` set
  (D-471) ring 3 has no counter to convert, and the page publishes a value again only once each
  world has its own clock page.
- **D-500** The time page is version 2 and carries a value, not a conversion (amends D-472): world
  time rounded down to the world's precision, one aligned `u64` that a compare-and-swap maximum
  only raises, so it needs no sequence lock and never goes back. The precision defaults to 1 ms,
  coarse enough to blunt timing measurement and fine enough for timeouts; finer time is the raw
  right's. `Uptime` and `Timer` serve the same rounded values, so neither bypasses the precision.
- **D-501** World time is host time minus the host time at which the world's clock started, so a
  world starts at 0 and never learns host uptime. The clock is a value spawn passes in, one root
  clock until worlds are objects, so a per-world clock replaces the value rather than a global.
- **D-502** While a thread with a world clock runs, the one-shot alarm is armed at least every
  max(precision, 1 ms), and the page is refreshed before every return to ring 3 (amends D-57).
  A program that never enters the kernel still sees time move, and a processor that runs no such
  thread arms nothing new, so an idle kernel still takes no timer interrupts.
- **D-888** A world clock publishes its last served value only after raising the page word,
  under the page lock. A reader that finds its rounded sample already covered can skip the
  lock and the write. Publishing before the page update would let such a reader return a
  value the page does not yet show. The refresh schedule and precision stay as in D-500
  and D-502.
- **D-503** Ring opcode 8 `Random` fills a range of the data page from the kernel generator and
  refuses `UNAVAILABLE` before it is seeded. It draws from the one kernel `Local` until a world
  key gives each world its own stream; a program never adds entropy, and no draw blocks.
- **D-504** Each world has its own clock: offset, precision and time page, started when the world
  is prepared on frames of its own arena and stopped when its record leaves the registry (amends
  D-501). The clock state sits in the world's registry entry rather than its record, because threads
  and queues resolve it by node and generation without holding the record.
  A child's precision is its parent's or a coarser one its creator asks for in the version 2 world
  descriptor; a finer one is refused `LIMIT`.
- **D-971** A world's clock origin is a signed count of precision steps from host time 0 (amends
  D-504). A world loaded after a restart has run longer than the machine, so its origin lies before
  the boot; an origin held at 0 made such a world read less than its captured time. Counting in
  steps keeps any captured time in range, so a restore has no clock refusal, and one word needs no
  lock where an origin beside a base would.
- **D-949** Correct the example in D-971. No path loads a world after a restart, since only kernel
  memory names a saved world. The origin lies before the boot when a world of coarse precision is
  captured in its first step after boot and restored before that step ends. The signed count also
  serves the loads across boots that Phase 16 brings.
- **D-505** The raw time right is a world's counter access, fixed at creation. The root holds it, so
  a grant has a source, and a child holds it only when its creator holds it and asks; a grant from a
  world without it is refused `DENIED`. Spawn binds a space with its world's access, each thread's
  task record keeps it, and every switch writes `CR4.TSD` for the arriving thread when it differs,
  reading `CR4` rather than keeping a per-processor shadow. A raw world's page stays in normal mode
  with no conversion: the conversion comes with its first reader.
- **D-506** `Random` serves each world from a `Local` of its own, keyed from the kernel `Base` on
  its first draw and after every reseed (amends D-503). The stream is not derived from the world
  key, because the world key stays stored for the handle mixers and placements, and a stream it
  derived would let a captured key replay every output.
- **D-507** Every precision is the root's times a power of two and every origin is a multiple of
  its world's precision, so all grids share host time 0 and of any two one refines the other
  (amends D-504). Worlds that compare readings then resolve nothing finer than their finest
  precision; unaligned origins or a precision such as 3 ms beside 2 ms would resolve finer. The
  descriptor stays version 2, since its layout is unchanged and only the accepted values narrow.
  World time from ring 3 becomes host time only through `WorldClock::to_host_ns`, which rounds up,
  so a `ChannelCall` deadline lands on the grid like a `Timer` one. A queue and a thread name
  their world by node and generation and resolve the clock at each use, so neither holds a registry
  entry's address. Since the raw time right is fixed at creation, the thread's task record copies
  its counter access when the thread is bound, and the switch reads no world state.
- **D-508** The generator's ChaCha20 and BLAKE2s arithmetic runs in place on the wiped secret byte
  state, one little-endian word at a time, so no named local, array or iterator holds key-derived
  words, and `mix_sample` and `add_seed_word` build their working bytes in a wiped `Secret`. This
  narrows what a stale copy can hold and claims no more: register contents, compiler spills and the
  `u64` a caller passes are outside what safe Rust can erase. `RDPRU` reads a free-running counter
  and AMD documents it as faulting with #UD, not #GP, when `CR4.TSD` is set. The Trap statement's
  fault covers it, retiring the thread, but that behaviour is unverified on AMD hardware here.
- **D-590** The generator's periodic reseed runs on the keyboard poller, the one kernel thread that
  already wakes every 10 ms, rather than on a thread of its own or in the timer interrupt, which
  may not read seed words for long. The call costs a clock read and a leaf lock until the
  interval has passed.
- **D-591** `libs/entropy` takes the wipe as a function pointer that each key-holding value stores
  and calls when it drops, rather than a trait parameter on every type, because the kernel has
  one wipe and the host tests another. BLAKE2s keeps its chaining value as bytes so the same wipe
  clears it.
- **D-592** A seed word is credited only if it differs from every word credited since the last
  reseed, at most four, and the reseed wipes that record. Remembering the last four across reseeds
  would keep seed material that, with the guessable counter sample, rebuilds an earlier key.
- **D-240** An NVMe or VT-d wait is bounded by the clock, through `timebase::PollLimit` for NVMe,
  with a spin count only where no clock exists yet or the clock has stopped, because an iteration
  bound depends on processor speed.
- **D-293** Every `wost` module that owns a static lock exposes `force_unlock(&PanicToken)` covering
  each one, and `panic::reclaim` calls every module's door, so the panic reporter never deadlocks on
  a lock whose holder will not resume.

## Native ABI, handles and rings

- **D-823** Restrict D-822 to the root supervisor. A physical-sector count reveals whether
  a shared controller range was resident. An ordinary inspection right still reads frames.
- **D-822** Expose cumulative subtree service through the existing inspection right.
  Store actual work separately from the scheduling floor, so waking up cannot mint a bill.
  Inspect samples one queue at a time. There is no shared counter on the dispatch path.
- **D-06** Every kernel object is reached through a process-local handle with rights bits, and the
  data path is shared-memory submission and completion rings beside a small synchronous call set,
  for batching and structural asynchrony. Ring structures carry versions, there are no privileged
  opcodes, and everything read from shared memory is validated.
- **D-78** Handles live in one global arena; a handle value is the slot's generation and index,
  tagged and mixed with a per-table value and decoded by `libs/handle-space`, and generations refuse
  stale reuse. A table's identity is a non-wrapping `u64` (D-204), a foreign slot answers `Stale`
  like an empty one (D-222), and type codes are never renumbered.
- **D-79** There is one ring mechanism, on kernel-owned pages: every operation posts exactly one
  terminal completion, completion space is reserved at submission so overflow cannot happen, each
  entry is copied once and then validated, and cancellation is advisory.
- **D-80** A signal or other unsolicited notice is a completion-queue entry, never a kernel-built
  frame on the user stack, so there is one event plane; its record waits for ring version 2.
- **D-110** A channel carries bytes and handles over bounded inboxes: a full inbox returns `Full`,
  an orphaned end returns `PeerClosed`, and a dropped end wakes its peer's waiters (D-127). A handle
  moves as object and rights; the sender needs `TRANSFER` and may only narrow, and asking for more
  than was offered is refused, never clamped.
- **D-111** A new program's handle table holds exactly one entry at birth, its bootstrap identity,
  and every later handle arrives by channel receipt or a handle-authorized ring operation, never by
  ambient minting.
- **D-113** Ring pages are allocated and kept by the kernel and mapped into the program without
  ownership, and `serve` reads them once into a snapshot and acts only on copies.
- **D-116** The `0x80` gate dispatches on `rax`, an unknown call answers `-ENOSYS`, and only `exit`
  does not return; completion room is reserved at the doorbell before a submission is accepted.
  `RingEnter` returns every completion posted during the call (D-461).
- **D-150** Every operation that can wait has a ring form and none is reachable only through a
  blocking call, because a runtime that multiplexes work onto fewer threads cannot live with a
  blocking-only door; the synchronous call path in `docs/roadmap.md` sits beside the ring under this
  rule.
- **D-151** A submission that can produce a handle reserves a handle slot at admission with its
  completion slot, so refusal happens at submit. `HandleTable` works through `&self` with held and
  promised counts in one atomic word and a `SlotReservation` whose `Drop` returns the slot (D-163),
  and a table commits its quota at construction, outside trap context (D-182).
- **D-164** An operation that cannot finish at once keeps its admission-time completion slot,
  `RingWait` returns at once when nothing is in flight, and Cancel posts its own completion while
  the target still gets exactly one `STATUS_CANCELLED`.
- **D-173** Read and OpenAt are ring operations on a 32-byte submission with data through a third
  shared page, so no user pointer is validated; OpenAt derives rights, a file getting `READ` from
  `TRAVERSE` plus the parent's universal rights. OpenAt refuses a path that names its starting
  directory, which would copy a handle without `DUPLICATE`, and a device or volume failure
  completes with the `IO` status (D-461).
- **D-174** Every submission field is a value ring 3 chose, so the kernel narrows it with `try_from`
  and refuses or saturates; `as` at that boundary only widens.
- **D-181** The native ABI numbers only the calls, opcodes and rights the kernel decodes; descriptor
  numbers, cursors and working directories belong to a user-space adapter.
- **D-192** A pending ring operation stays in its slot, marked settling, until its terminal
  completion is posted into the room reserved at admission; ring pages are reclaimed only once the
  queue is quiet.
- **D-221** Each ring direction is single-producer, single-consumer, and the 32-bit index is the
  only synchronization edge: write the entry, then release-store the index; acquire-load the index,
  then copy the entry once. A `Shared` allocation becomes either `SharedBytes` or one `SharedRing`
  (D-269), and publication words are accessed by one aligned dword `mov` in assembly, never a Rust
  atomic, because ring 3's plain stores make a Rust atomic over them unsound (D-282).
- **D-526** Handles are 64 bits with an 18-bit slot and a 44-bit generation, and a slot whose
  generation would reach the limit retires (amends D-78). Each process's table is an object in its
  world's arena, and its mixer is derived once from the world key and the process ordinal and
  stored, so a value is a function of the key, the process, the slot and the generation and
  reveals no other table's allocation order. A retired slot stays charged to the quota.
- **D-527** Ring version 2 is one page of 64-byte submissions and 32-byte completions, and buffer 0
  is a separate data page beside it: arena frames are not contiguous, a submission names a byte
  range by buffer and offset, and a completion carries a second value. Each opcode reads only its
  own fields, and a nonzero field it does not use or any flag is refused with `DENIED`. `Random`
  takes its range from the buffer fields like `OpenAt` and `Read`.
- **D-528** A handle entry names its object by a copyable `ObjectRef`, and only `acquire` and
  `release` change what keeps an object alive: a handle holds one strong reference, `Duplicate`
  takes another before it installs, and `Close` or the table's teardown releases it. The table's
  entries sit behind one object lock, so a strong-count change from the object's pool leaf can run
  under it.
- **D-529** File work names its queue by world and `Local`, and a queue cannot be destroyed while
  an operation holds its pending entry, so the pending entry is the running item's durable count.
  A process's table and ring are destroyed by the collector after the queue is quiet; a hold that
  still borrows either refuses that step without changing anything, and the next collection
  retries it.
- **D-530** An `ArenaFrame` can back a shared mapping, so the ring page and buffer 0 are frames of
  the process's world. The mapping keeps the frame alive through the same keepalive a shared run
  uses until mapping records replace it.
- **D-981** One process's event count can be named by a handle and raised from another world.
  `EventOpen` gives a process a handle to its own event with `DUPLICATE TRANSFER WRITE`. The handle
  is a weak name that may enter any world, and `EventRaise` through it returns no count. A raise
  wakes one thread per wait queue, and that thread wakes the others in its own context, so the
  raiser's cost does not depend on how many threads the target parked. `EventRead` waits for the
  same count on the ring, and checks the count and takes its pending slot under the lock an advance
  takes next. A service can then sleep in one place for every client and queue, without a pending
  read for each. Amends D-852, whose count was process-local.
- **D-982** An event handle cannot be withdrawn while its process lives, and raises are not limited
  in rate, because the holder pays for them and the process's wakes are bounded by its own waits. A
  process that holds an event handle cannot be captured in a snapshot, since the name would mean
  another process in the copy.
- **D-985** `RingEnter` wakes the ring after it leaves an operation pending, and so does a call that
  outlives its deadline because its peer had already answered. No operation then needs a recheck of
  its own for the case where a thread sleeps in `RingWait` while another submits. Three operations
  had that gap. The cost is one atomic add, one swap and a look at the wait list for each operation
  left pending.
- **D-1022** `RingWait` takes the completion tail its caller last read and returns at once when it
  has moved. The end of a process, a kill and a file open post from another thread, so a program
  waiting for two of them could read the tail, miss a completion and sleep until the other. Polling
  with a timer was the alternative.

## Processes

- **D-852** One process-local event count coordinates workers across queues. Signal
  advances the count before waking, and wait rechecks it under the list lock.
  Workers keep their predicates in user memory. No address crosses the boundary
  and no timer polling is required. Calls are independent of the submission ring
  so a worker need not race its coordinator for a ring slot.

- **D-817** A world stays Dying until its descendant set empties. An early detach could
  recycle an index still named on a child's scheduling path. The reaper defers closure and
  continues other work. This adds a downward dependency to closure, bounded by tree depth.
- **D-808** The root can delegate every other arena slot. A descendant costs one bit in each
  ancestor's record. The life lock protects membership through the registry generation read.
  Detach clears the bit before slot reuse, and a closed ancestor stops answering membership
  queries. Teardown takes generation snapshots one word at a time. This keeps one record page
  per world and bounds stack use independently of the number of descendants (amends D-545).

- **D-07** Native process creation is spawn-only with explicit grants and no fork, because fork is
  an implicit inheritance path beside the grants the kernel audits.
- **D-100** Until the user-space loader of `docs/roadmap.md` replaces it, the initial program is a
  Limine module and the loader refuses any segment that is writable and executable, runs past the
  file, overlaps another or reaches the kernel half; pages are filled before they are mapped
  read-only or executable.
- **D-117** A retired program becomes a zombie that the one service worker collects, never the dying
  thread (D-203). It keeps its ring and everything its in-flight operations can touch until
  `Queue::abandon` has ended each with a `CANCELLED` completion (D-153, D-167); reclaim then
  releases the handle table, the ring and the address space.
- **D-531** A process is an object in its world's arena with a state machine from `libs/world-tree`,
  and its teardown is a fixed sequence of steps the service worker's reaper runs in FIFO order; a
  step that must wait sends the process to the tail (amends D-117). Its status is written once to
  an observation in the spawner's world, which the process names only weakly.
- **D-532** An exiting thread never frees its own slot: a process's thread leaves it `Retired`
  until its teardown has seen it off the processor, and a kernel thread leaves it `Exited`, reusable
  only by another running thread. The reaper's queue is bounded by the thread slots until thread
  records live in arenas.
- **D-834** `MemoryCopy` copies overlapping ranges in one object in the direction that preserves
  the source until read. The fixed bounce buffer alone cannot preserve a source longer than the
  buffer when a forward copy overwrites the next chunk (amends D-533).
- **D-533** A memory object is a page array of arena data frames in its world, and its state word
  moves by compare and swap from `libs/memory-object`. A seal changes the state first, then seals
  every frame under the object's lock and waits for the flush, then renews the handle's entry in
  place under the next generation with the sealed rights, so the old value stops resolving and the
  slot is unchanged. The handle's generation is checked renewable before anything changes; a close
  racing the seal is ordered after it and leaves a sealed object with no handle. The frames sit
  behind an object-rank lock rather than a leaf, because sealing a frame takes the frames leaf.
  `MemoryCopy` moves bytes through a kernel stack buffer, so no two object locks are held together.
- **D-534** The kernel places each process's stack, ring, buffer 0 and time page from a seed
  derived once per address space from the world key with its own ordinal, sampling eight words
  per placement from the seed and a stored counter, and the entry block (version 3) names the
  three shared pages. Placements stay above 4 GiB, where position-dependent images link, and the
  stack keeps an unmapped guard page. A seed per process ordinal shared with the handle mixer was
  the alternative; a space ordinal keeps the seed with the space that C9's `SpaceCreate` makes
  without a process.
- **D-535** A user leaf names an arena data frame by reference: `AddressSpace::map_frame` counts
  the leaf in the frame's own token, readable and writable apart, and `clear_frame` clears only a
  leaf that names that frame and returns its `Flush`. A token with a writable leaf cannot seal, one
  with any leaf cannot be released or surrendered, and a token that was ever mapped waits for every
  other processor to pass the newest shootdown before it seals or frees, so no safe caller can free
  or seal a frame ring 3 still reaches. The counts fit the token's padding because tokens fill
  object pages; a per-frame pending flush did not fit. Read-only leaves stay counted over a seal.
- **D-536** A space's mapping records are the placement records: a kernel placement records its
  stack, ring, buffer 0 and time page (a guard page is a record of its own), `Map` records a range
  of an object and `Unmap` removes a whole record. An object record holds a strong reference, and a
  writer while it maps `WRITE`, released only after the flush that cleared its leaves has
  completed. The records live in one arena page of the space's world, so the space is small to
  move. A `Map` or `Unmap` takes the space out of its process for the operation, so no lock is held
  while it maps or waits; the caller is the process's one thread. Page tables stay kernel frames,
  and the ring, buffer 0 and time page stay shared mappings kept by the address space until
  reclaim.
- **D-537** The in-kernel loader validates the image first, so the spawn's one earmark covers each
  segment's object, then writes each segment into a sealable object, seals it read-only or
  executable against the world's code quota (65536 pages for the root), and maps it by record. A
  refused spawn and a process teardown both clear by record and then reclaim, so there is no
  region ledger and no rollback. A memory opcode holds a strong reference for its length, so a
  close racing it leaves the last release to the opcode.
- **D-538** A user space's roots and every table `map_frame` links are arena `Table` frames taken
  from the caller's earmark, sized by a bound for the run (`x86_paging::tables_for`: one more than
  the spans at each of the three levels below the root) rather than by a walk, so a spawn or a `Map`
  that cannot pay is refused before any table or record changes. The space holds the tokens and
  returns them at reclaim; one dropped unreclaimed surrenders them to its arena's dissolve rather
  than freeing tables a processor may still walk.
- **D-539** The ring, buffer 0 and time page are mapped by record through `map_frame`, and the
  space keeps its own `SharedFrame` reference to each until it has cleared their leaves and waited
  for the flush, rather than reordering process teardown so the queue outlives the space: the
  frame's lifetime then follows its leaves, the queue may go first in teardown and in a refused
  spawn alike, and `libs/world-tree`'s proven step order stays as it is. The shared mapping doors
  and their keepalives are deleted. The time page is an arena frame of the root world, made when
  the root world starts, since no arena exists when the clock starts.
- **D-540** An `Unmap` returns the tables it emptied to the arena at once, after the flush that
  removed their leaves, rather than only at teardown: a world is then charged for the tables its
  live records need, not for every address it ever touched, so a program that maps and unmaps at
  fresh addresses neither drains its world nor reaches a refusal. Kernel placements also stop
  below the last user page, which no mapping may hold.
- **D-541** No path a ring operation or a spawn reaches takes kernel heap for its tables or shared
  pages: a user space names its arena tables only by their links and rebuilds each token from the
  tree, checked against the frame table, when it returns or surrenders them; an `Unmap` chains the
  tables it unlinked through their first entry, which a stale walk reads as not present; a shared
  frame keeps its holder count and token in an object frame of its world, one more frame per
  shared page in the earmark; the entry enclave is checked by walking again instead of by lists.
- **D-545** A world's descendant set is a fixed array of 63 entries inside its record, and the
  root's descendants limit is 63, rather than a run of arena frames sized by the descriptor: the
  record then stays one object page with no second structure to build or unwind, at the cost of at
  most 64 live worlds until the set needs to grow.
- **D-546** A dying world's node generation is bumped and its registry entry freed before its arena
  dissolves, not after: the frames lane frees the arena node only when the last chunk dissolves,
  and a creation may take that node at once, so the entry must already be Free. A stale reference
  fails on the generation either way. The `WorldKill` callers are completed from the copy the
  teardown took before that last chunk.
- **D-547** Teardown stops a world's threads through the existing thread table: it wakes each
  waiting thread of the world, every thread of a world that is not Live retires at its next return
  to ring 3 with its process killed, and the teardown waits until each is retired and off its
  processor and the world's process pool is empty. Steps T3 to T6 release nothing of their own,
  because the processes' own teardowns release their queues, tables and spaces and no mapper slot
  or endpoint reaches another world yet.
- **D-730** A detaching world credits the nearest ancestor still holding a set with its own slot
  and its unspent budgets, not with its whole limits, and each descendant still dying returns its
  own share when it detaches. A set's members and its budget then fall together, so a create after
  a kill is refused instead of overflowing an ancestor's set. Waiting at `Quiesce` until the
  world's own set is empty would also hold the bound, but it makes one teardown wait on others.
- **D-731** A child is published under its own life lock only while every ancestor is Live, and a
  dying world's teardown reads each member under that same lock after the world turned Dying, so
  the publish and the kill that reaches the child are ordered and a refused publish unwinds like
  any refusal; the confirm steps after the publish are gone. Holding each ancestor's record until
  a confirm ran would only delay its detach, since closing its pins already makes it dead, and
  nested ancestor locks break the rule of one object lock at a time.
- **D-732** A spawn counts itself into its target world under the world's life lock, only while
  the world is Live, and the teardown's `Quiesce` waits for the count to reach zero. A pin does not
  fit: its drain comes after `Quiesce`, closing the pins makes the world Closed at once, so a late
  process could no longer resolve its world to tear down, and the pin count also holds foreign
  teardown pins that `Quiesce` must not wait on.
- **D-734** A world record is built in its slot with a zero key and dropped in its slot, never moved
  out, so its key and stream are wiped where they lie and no copy of the record reaches a kernel
  stack. The key is drawn into a buffer wiped on drop and copied into the slot under the record
  pool's lock before the publish, the only time before which nothing reads it. The teardown holds
  the record alone once no hold borrows it; `hold` and `unpublished` read the state under the record
  pool's lock and refuse Closed, a pin is counted before Closed and drained by `ClosePins`, and the
  creator's holds touch only Free worlds, so none can join before the drop. Closing the record pool
  with the record still in it would also keep it off the stack, but it forgets the record instead of
  dropping it.
- **D-740** Each arena keeps its surrendered frames on a list linked through their frame records
  (amends D-525's scan): `surrender` turns the record from `Arena` to `Surrendered`, which keeps the
  arena and kind and adds a 26-bit link to the previous head, under the frame lock it already
  takes, and dissolve pops the list. Dissolve refuses while a token is out, so the list is every
  frame the arena still holds, and a kill costs what the world holds. The record carries the link
  because a surrendered table may still be walked by a processor until its flush, so its own
  entries cannot.
- **D-548** A pin is a `wost::sync::PinGuard` at rank `Pin`, below the object locks, plus a counted
  slab hold of the world's record; object locks under it are taken as leaves at rank `Object`, so
  no guard lends its token and no equal-rank pair lock is needed.
- **D-549** An arena object is built in its slot and never moved in by value: `insert_with` writes
  the value its closure returns straight into the slot, and an object that is mostly a fixed array
  (a directory node, a handle block, a memory block, a space's records) is a `Blank` constant that
  `insert_blank` copies into the slot. A debug build otherwise keeps several copies of each large
  value on a 32 KiB kernel stack, and a stack overflow is terminal; a larger stack only moves the
  limit.
- **D-550** `Records` changes in place: `insert`, `remove` and `carve` each end in one private
  function that borrows the entry array and the count together, with a lemma before the call that
  shows the new records sorted, so the type invariant stays and no 2.5 KiB copy of the array is
  made.
- **D-551** An endpoint is a pool record of about 600 bytes holding its descriptors and armed
  readers, built in its slot, plus one arena data frame for its 2304-byte byte ring and its 32
  moved references, each encoded as 24 plain bytes, so neither a write nor a destruction holds a
  page-sized value on a kernel stack.
- **D-855** The endpoint uses the same bounded FIFO that Verus checks in
  `channel-state`. A count identifies the occupied prefix. Appending takes one store
  and a count increment. Removing a reader shifts only its successors. The kernel
  matches reader identities and follows peer records under their locks. The unused
  linked queue and single-hop routing model are retired.

- **D-552** An endpoint keeps 8 armed readers in a fixed array in its record instead of a list
  linked through the readers' pending entries, so a write, a cancel and a destruction each touch one
  endpoint lock and no other object's; a ninth waiting read answers `NO_ROOM`.
- **D-553** The message limits are defined once in `native_abi::limits`; `libs/channel-state`
  bounds a message only by its rings and the kernel checks the ABI limits when it reads a
  descriptor (amends the L4 admission check).
- **D-554** A dying world's endpoints that hold only each other are found by walking its endpoint
  pool for any live slot (`object_pool::Slots::first_live`) and destroyed when the teardown
  detaches the world.
- **D-555** Only an endpoint's own world destroys it. A last reference released under a pin of the
  endpoint's world puts it on that world's condemned chain, and the reaper destroys the chain as the
  owner, because a destruction reaches other worlds and a pinned step may not take a second pin.
- **D-556** A re-home copies the old endpoint's inbox and frame into a spare frame under its lock,
  installs them in the new endpoint under the new one's lock, and forwards the old one only if its
  inbox and link are unchanged, else copies again, because no two endpoint locks are held together
  and a peer may commit meanwhile. Each retry follows a commit into a bounded inbox or a link
  change, and the spare frame, paid by the reader, returns once the copy is in place.
- **D-557** A world's endpoints are destroyed at `Detach`, after `ClosePins`, not at
  `DestroyObjects`, because steps of other worlds pinned while it was live can reach them until the
  pins drain. A step that cannot pin a world because it is no longer live treats its endpoint as
  closed and leaves its references to that world's teardown.
- **D-558** A cross-world write refuses a moved memory object with `DENIED` until memory objects
  cross worlds, and a memory object that reaches another world inside a re-homed inbox installs as
  a dead entry. A moved endpoint whose world still holds other handles to it leaves them naming the
  forwarded record, which reads and writes as peer closed, instead of refusing the move.
- **D-559** The kernel's spawn takes a target world and consumes the birth endpoint it is given,
  re-homed from the spawn's earmark when it lives elsewhere, so the self-test kernel can start two
  programs connected at birth in two worlds. The spawner's observation still lives in the target
  world, so a spawner lets it go before it kills that world.
- **D-733** A spawned program's observation lives in and is paid from the spawner's world, the
  root for a kernel spawn, not the target world (amends D-559). The target world can then die
  while its spawner still reads the observation, and the dying world's pools hold nothing of the
  spawner's. Keeping it in the target world would need the spawner to let go before every kill.
- **D-710** A ring call's cell and staging live in the caller's queue, one per pending slot, and a
  reply right names the queue, the slot and the cell's generation. The queue outlives every pending
  operation and its teardown already waits out a hold, so no party that reaches the cell from
  another world ever destroys anything; a record per call would need its own deferred destruction.
- **D-711** At admission a call prepays, from its caller's world, a table slot per declared reply
  handle, one staging frame and `Endpoint::rehome_frames_for(n)` frames for the reply's handles,
  because a re-home of n endpoints takes record pages and a spare frame beside one frame each, and
  the caller cannot refuse once the reply has happened (amends choice 10 of the core design).
- **D-712** An object reference is encoded in 32 bytes, since a reply right names three words, so a
  transit slot is 40 bytes, and an endpoint's frame keeps the caller of each descriptor holding a
  call after the moved references; the frame is then exactly one page (amends D-551). A handle
  table page holds 32 entries instead of 64, since a wider entry no longer fits 64 to a frame.
- **D-713** A call's cell turns `Queued` inside the inbox commit, under the endpoint's lock, so the
  entry and the queued call appear together. A reader delivers the call after it drops that lock,
  because a pin is never taken under an object lock; a cancel or deadline in between discards the
  entry with its handles, as if it had come first.
- **D-714** A `Reply` whose own content is refused (a malformed descriptor, a refused moved handle,
  a handle that may not enter the caller's world, or more than the caller's room, `TOO_SMALL` with
  that room) keeps its right and changes nothing. Only a reply, or a claim the cell refuses, spends
  the right.
- **D-715** A peer's outcome is taken only in the caller's context, at its next ring wait; the
  caller's own cancel, deadline and teardown end a call at once. A cancel or deadline that loses to
  the peer leaves the call to complete with the peer's outcome: the cancel answers `NOT_FOUND` and
  the deadline is dropped. A caller's teardown waits while a reply is being copied in.
- **D-716** The channel opcodes refuse a buffer index other than 0 with `BAD_BUFFER` instead of
  reading buffer 0. `BufferRegister` waits for the synchronous calls, since the ring reply writes
  the caller's buffer 0 directly.
- **D-717** An endpoint has one handle: endpoint handles never carry `DUPLICATE`, so `Duplicate`
  answers `DENIED` and every move, within a world or across, is a move of its only handle. A
  handle left naming a forwarded record would answer peer closed while the peer lives, a wrong
  answer about the peer once calls exist, and a strong-count check at the move leaks through an
  inbox that later crosses and refuses a sole handle while a peer's write holds the endpoint for a
  step. Forwarding stays only for a peer's write that races a re-home. Amends D-558 (the clause on
  other handles to a moved endpoint) and the endpoint rights of D-551 and the core design.
- **D-718** A re-home freezes the old endpoint from its copy to its forward, inside one pin of its
  world, and copies once. A close is recorded and passed to the new home, and a commit or a
  repoint that meets the freeze waits it out holding nothing and then follows the forward, since
  the freeze is one pinned step that waits on nothing; a commit refused `FULL` there would report
  a full inbox that had room. The peer's current record and the new home are then pointed at each
  other before the old record is released. A copy checked and retried could be driven to retry
  without bound by a peer re-homed back and forth, and a retry cap would refuse a read no party did
  wrong. Amends D-556.
- **D-719** A handle in a re-homed inbox meets the admission rule of a direct write into the
  reader's world, checked on the frozen copy, and one refused arrives dead while its reference
  stays in the old record's transit slot for that record's destruction in its own world. A refused
  re-home of the whole endpoint would also keep memory out of a pin, but it would take a channel
  from a reader that did nothing wrong for one handle it carries. Amends D-558.
- **D-720** Every channel admission (`ChannelCreate`, a read, a reply install, a spawn's birth
  endpoint) earmarks `Endpoint::frames_for(n)`: per endpoint it makes or re-homes, one data frame
  and a record page with its full directory path. A bound shared across one operation assumes no
  other insert takes the slots of a page it opened, which several processes in one world break.
  Amends D-711.
- **D-721** A read that ends without taking the head message, whatever it answers, or is cancelled
  after its wake, wakes the next armed reader, instead of a write waking every armed reader, so a
  write still readies one read. The pass is made at the one place a read completes, so no answer
  can be left out of it, and a pass that finds no reader or an empty inbox does nothing.
- **D-722** A forwarded record outlives every link that names it. The steps that follow links (a
  write, a repoint, a close) reach a dying world's endpoints under a teardown pin, and a dying
  world's `DestroyObjects` step, while other worlds can still pin it, points the other side's record
  that still names one of its forwarded records at the forward, setting it only if it still names
  the old record, so a later relink is never undone. The re-home itself does the same after its
  repoint and before it releases the old record, since that release is the only point where a live
  world's forwarded record can lose its last reference; destroying a forwarded record then has
  nothing left to move. A re-home starts only while its world is live, checked under the old
  record's lock, so that step sees every forward. A repoint then closes its new home only when the
  peer closed, or was never forwarded and is gone or in a dying world. A teardown that waited for
  each re-home in flight instead would let a reference into another world hold that world's
  teardown. Amends D-557.
- **D-723** A repoint names the peer's record in the new home only after relinking that record,
  then reads the record back and closes the home if it links elsewhere without a forward. The
  relink, the home's settle and the read-back are one step under the pin of the peer's world with
  interrupts off, taking the two endpoint locks one after the other, so that world cannot close
  inside the window and a peer forwarded meanwhile reads back as forwarded. The peer's close reads
  the home after it takes its own link, so one of the two always sees the other, without holding
  two endpoint locks.
- **D-724** The walks that move a forwarded record's names, and a close toward the peer, follow at
  most one forward of the other side, and a move starts again at most once, when the record it
  started from became unreachable and the new home's link changed. Past one forward, the other
  side's re-home has finished, its own repoint and move named the new home, and no record copies the
  old name afterwards; a close's later re-home finds the closed endpoint in its repoint. A new home
  the move finds frozen or forwarded was installed, so its own finished re-home moved the names. So
  a teardown's walk costs at most a few visits and three waits on a freeze per record it holds,
  whatever other worlds do, which keeps the Kill statement; an unbounded follow let a bounced end in
  two other worlds stretch it.
- **D-759** A write follows every forward of its peer, and when the record it reaches is gone or
  names another record of its side it starts again from its own link; it moves on through at most
  four records and then answers `BUSY`. A re-home moves the writer's link before it releases the
  old record, so a gone record that the link still names means the peer closed, and a live peer is
  never answered `PEER_CLOSED`. Following one forward per attempt refused a live peer that moved
  twice, and an uncapped restart let a world that bounced the peer stretch one write without bound.
  A mark that held the peer's repoint until the write ended would make a reader's re-home spin on a
  preemptible write in another world, and waiting for the writer's own link to move costs one wait
  per re-home of the peer, so neither bounds the write. Amends D-718.
- **D-481** The ring 3 witness is a cargo-built static `ET_EXEC` linked at `0x400000`, and the
  loader maps each segment at its `p_vaddr` with no per-program shift, because a position-dependent
  image holds absolute addresses that a shift breaks and the in-kernel loader takes no `ET_DYN`;
  each address space is already separate. Position independence and randomized placement return
  with the user-space loader (amends D-100).
- **D-191** `ProcessConstruction` owns the new address space and every mapped range until the thread
  is published, so any refusal in spawn rolls back through one owner, and `load_image` checks that
  the entry lies in an executable segment before taking a frame.

- **D-750** A registered buffer stays registered until its process ends, and registering an index
  already taken answers `BUSY`. A reply copies into its caller's buffer under a pin of the caller's
  world, where no reference may be released, so the buffer must outlive every call admitted against
  it without the copy taking a reference of its own. Replacing or dropping a registration would
  need that per-copy reference, released only after the pin. Amends D-716.
- **D-751** Each thread of a process holds its own binding of the process's space, and the space
  counts the bindings it hands out and reclaims its tables only once every one came back released.
  The reaper gives each exited thread's binding back before it frees the record. One binding shared
  through a count in the process would free the tables on the first thread's exit, or need a
  binding that outlives the task record it names.
- **D-752** A space operation (`Map`, `Unmap`, `ThreadCreate`) while another thread of the process
  has the space answers `BUSY` instead of waiting. The space leaves the process for one operation,
  which may wait on a flush; a thread lock around it would add a rank and a blocking path for a
  case a program can retry.
- **D-753** A process ends with the status of its last thread's `ThreadExit`, decided when the
  reaper counts that thread out, unless `Exit`, a fault or a kill ended it first. Deciding at the
  call would race two threads that exit together, each seeing the other still alive.
- **D-754** Every thread record debits its world's threads budget when it is made and credits it
  when it is released, kernel threads in the root world included, so a world's threads limit
  bounds its threads and its children's shares together. Thread records hold two to an object page,
  since each now carries its binding, start and call cell.
- **D-755** A synchronous caller's cell and staging lie in its thread record, and a reply right
  names the thread: a tag bit in the call word tells a thread cell from a pending slot. A cell per
  queue slot beyond the eight would bound a process's blocked callers by a fixed array; a thread
  record already lives as long as the wait, and its teardown waits for the call's outcome as a ring
  caller's does.
- **D-756** On a hand-off the server takes the caller's entity and records as `charge_to` the call
  it was handed and the root of the chain; while the server has received both calls and not
  finished replying to them, each charge of the server also debits the root caller's lag.
  Charging only the caller's entity would leave the server's own vruntime still, so a server that
  never answers would win every pick on its processor; the debit makes the caller pay within the
  lag clamp of one slice. The donation is checked against the calls' cells at each charge rather than cleared by
  an event, so it ends with the call however the call ends, a reply on another call does not end
  it, and a middle server bills the root again once its own call returns.
- **D-757** A synchronous caller killed or past its deadline takes the `Cancel` or `Timeout`
  transition itself; when that is refused because the peer decided the call or is copying a reply
  in, it waits without a deadline for that outcome, which one pinned step completes. A woken
  `Receive` passes the wake on when it does not take the head message, as a ring read does, and a
  refused reply in `ReplyReceive` is reported only by `REPLY_REFUSED`, since the call returns the
  receive's status.
- **D-758** A thread checks its process's ending and its world's death after it registers a wait,
  and ends that wait itself when either holds; the stop that an ending process runs walks its
  world's threads once and starts a pass again from the head when the pass's first thread left the
  list. A wait registered after the walk passed its thread is then never left blocked. Repeating the
  stop until the threads are gone, as a world's teardown repeats its stop each round, needs a driver
  that runs while a thread stays blocked, and a process's ending has none. Only threads of the
  same world leaving can restart a pass, so a world that churns its threads delays only its own
  process's ending; a cap that finished with one walk of the whole list was rejected, because that
  walk holds interrupts off for as many threads as the world has and so lets one world stretch
  another's timer latency.
- **D-760** Only a shareable memory object enters another world, and only from its owner: the
  read that installs it releases the sender's count and leaves the reader a weak name, dead when
  that count was the last. Sending the last reference is not refused at the write, because a
  sibling's close can still race it and only the read's release decides it exactly. A sealable
  object stays home, since it has no mapper slots and its seal needs its single handle, and a
  foreign name does not move on, since a third world could then map through slots it never saw
  being lent.
- **D-761** A map of another world's object claims its mapper slot, maps and commits while the
  mapping process has its space out for the operation, holding the owner world's record rather
  than pinning it, and only while the object keeps a strong reference. Claiming before the space
  was taken would let a revoking owner find no record, free the slot and release frames the claim
  then maps, and a pin cannot span the flush a fill may wait for.
- **D-762** A memory object's last release ends it at once when no slot is claimed and no other
  world holds it; otherwise, and always under a pin, it joins its world's chain of doomed objects,
  which the reaper revokes and ends. Ending every object through the reaper would delay each close
  for the common unshared object, and keeping a mapped object alive until its mappers unmap would
  let another world keep the owner's frames.
- **D-763** A dying world revokes every mapping of its objects in other worlds in the step that
  stops its threads, and its processes release their tables only once that revocation is done; it
  ends the objects it still has, those in transit included, in the step that revokes mappers.
  Revoking only in that later step lets a process teardown close an endpoint first, so a mapper
  told its peer closed could still find the mapping, and revoking before the threads stop does not
  help, because a thread returning to ring 3 retires on its own and its process's teardown closes
  its endpoints at once. Moving the step would change the proven teardown order in
  `libs/world-tree`.
- **D-764** `MemoryCreate` reads `second` as the mapper slot count, at most `limits::MAPPERS` (64),
  and refuses slots on a sealable object, without a new ring version: a program built for the
  earlier kernel passes 0 and gets the same answers.
- **D-765** An owner revokes a mapping by taking the mapping process's space when it is in the
  process, and otherwise marks the process under the lock that holds the space; the operation that
  has the space out, or the teardown clearing it, takes down every record whose slot is being
  revoked, waits for its flush and frees its slot before it puts the space back, and a mapper that
  takes its own mapping down frees a revoked slot itself. A revocation then waits at most for one
  operation of the mapping process and at most 64 records taken down, however busy that process
  keeps its space. Retrying until the space is in let a process that maps and unmaps from several
  threads keep it out forever and hold off the owner's kill. A list of posted revocations repeats
  what the space's records already name and outgrows the process's record. A lock over the space
  would hold a spin lock across fills and flush waits, and a sleeping lock would make every map
  and unmap of the process queue behind a dying owner.
- **D-766** A ring's waker outside its process (a write or a peer's close that readies a ring read,
  a server's outcome that readies a ring call, a kill's answer, the service worker's finished file
  work) wakes only the oldest linked waiter on the ring and marks the ring for a pass-on. The first
  of the process's threads to leave its wait after that serves every ready read and wakes the
  ring's other waiters in its own context, once per mark. A linked thread always runs that step
  when its wait ends, whether woken, timed out or stopped by its process's ending, so the single
  wake is never lost, and every thread waiting on the ring still returns once a completion is
  posted, since the kernel cannot tell which thread will reap it. The waker's own work per wake is
  then constant; it still takes the ring's wait-list lock, which the reader's threads also hold, so
  its wait for that lock is not yet bounded. Rejected: waking the whole list from the waker, which
  billed one world for another's thread count; a capped batch from the waker, which still bills it
  up to the cap for no gain over one; and passing on from every woken thread, which wakes threads
  that already waited again.
- **D-767** A staged space is an object of its world named by a handle with `TRANSFER MAP` and no
  `DUPLICATE`; it never enters another world, and a `Map` of another world's object into it is
  refused `DENIED`. A mapper slot names the process whose space maps the object, and a staged
  space has no process, so an owner could not revoke such a mapping, and a copy into a descendant
  would need a new slot from a third world. Rejected: slots that name a staged space (a second
  revocation path for no caller) and carrying the foreign name into the copy.
- **D-768** `ProcessSpawn` is not infallible past its checks, because a thread record, its kernel
  stack and its task slot are not yet earmarked with the world's frames. The bootstrap endpoint
  moves into the new table and the space is installed only in the step that admits the created
  thread to its process, before it can run; a thread that cannot start leaves the staged space as
  it was (the ring, buffer 0 and time page records taken down again) and the endpoint in the
  caller's table. Rejected: re-homing the endpoint before the thread exists, which cannot be
  undone, and prepaying threads, which is the scheduler rewrite Phase 8 owns.
- **D-870** Amend D-768. Reserve the thread debit, arena frames and an unmapped task stack slot
  before building a process. Block concurrent reuse of the slot with its window bit and release
  the bit directly on an early refusal. Only a mapped stack needs an unmap and flush. Keep the
  world's spawn guard through rollback and publish the thread after installing its space and
  bootstrap endpoint.
- **D-769** `ProcessSpawn` takes the space and bootstrap handles out of the caller's table as one
  move, so a sibling's close or move refuses the spawn or waits for it, and restores both on a
  refusal. The space handle needs `TRANSFER` beside `MAP`, and the endpoint needs `TRANSFER`. The
  new table gets the endpoint as its first entry with exactly the rights the caller held, so a spawn
  never widens them.
- **D-770** A spawn into a descendant copies each object its staged space maps once, keeping the
  object's kind and the state the spawn's plan saw, so a seal after the plan leaves the copy
  writable and undebited, and debits every sealed executable copy to the quota its original was
  charged to before anything is built, all or none. The copy credits that quota when it goes. The
  staged space stays its own after the spawn and is cleared when its last reference goes.
- **D-885** A descendant launch can stage one private page from a sealed read-only initializer
  in the launching world. The child prepays its private frame. It shares the initializer read-only
  if the source colour is in its reservation and the initializer has no ordinary alias in that
  space. With an alias or a colour mismatch, the private page is copied at launch. The shared page
  retains both the source world and the initializer, including while the ancestor's reaper drains
  object references. The first write changes the leaf to the child's read-only copy, drains the old
  translations, enables writing and drains again. The space operation serializes first writes and
  unmap. A shared page releases its source after the old translations have drained. This extends
  D-770 for the loader's initializer. Whole-world snapshot and clone enter in Phase 11.
- **D-886** Keep the descendant barrier before the ancestor's forced memory-object drain.
  A private mapping names its ancestor and initializer by generation and retains a logical
  reference. A descendant leaves the ancestor's set after clearing its spaces, so the ancestor
  keeps its initializer through the last leaf and shootdown without retaining slab addresses in
  the child's arena. The same barrier protects the ancestor's scheduling account through
  descendant teardown before the later close-pins step (amends D-885).
- **D-890** A native thread yields its continuation at a cooperative checkpoint. The
  manager requests freeze and resume through the ring. Both operations answer immediately.
  Saving the SysV preserved registers on the user stack leaves no kernel stack in the
  continuation. The root holder needs the distinct FREEZE right. The life lock serializes
  the last arrival with admission, freeze, resume and death. Each waiter tests its resume
  generation again under the wait list lock.
- **D-891** Root owns the snapshot and supplies its sealed backing to descendant clones.
  Each mapped copy retains a reference through the flush. Capturing a cooperative leaf
  requires empty handle tables so a transferred right cannot acquire a second holder.
  The entry stub saves the preserved registers on the user stack. A clone reconstructs
  the memory, queue indices and thread base before it continues at the saved return
  address with a fresh world identity.
- **D-892** A stored snapshot handle binds a length and SHA-256 digest on a separate
  world volume. Only the kernel issues a receipt and only after publication. The
  manager can release the original pages before restore. Keeping the receipt outside
  the device prevents a replacement index from choosing another continuation. The
  boot image reader and the world writer have distinct owners and exclusive mounts.
- **D-893** A resident snapshot is immutable. Each reader takes a counted reference
  before borrowing its pages and releases it after the borrow ends. This lets separate
  ring entries restore from one image in parallel without holding a lock across frame
  allocation. The single ring producer recycles submission slots after the kernel
  publishes its head and matches completions by token.
- **D-894** Snapshot the original per-colour donation. A dying descendant can release
  its budget before the last frames return, so a balance sampled during teardown does
  not describe the grant. Each restored clock carries the new identity in its generation
  word before a process maps it.
- **D-895** The world archive compares full pages before reusing a dictionary slot.
  The hash selects candidates only. Zero pages have a separate encoding. Bounded
  read-ahead stays within the world partition, and the store verifies both its chunk
  references and the complete stream before the kernel interprets it.
- **D-896** Amend D-891 to admit a handle to a private writable memory object.
  Restore binds the slot to the same copy as its mappings and retains its rights.
  Free generations and retired slots survive so closed handles stay invalid.
  The ring carries the XOR between the saved table mixer and the new one. This
  lets a continuation translate opaque handles without scanning its memory or
  inheriting the source world's key.
- **D-897** Adjacent process images can retain the same sealed backing. Capture
  compares the entire object, including pages outside the mapping, and requires
  equal seals and extents. Each image owns a counted reference. The archive uses
  the preceding process's mapping to recover the object without allocating and
  sealing its pages again. Writable objects are always independent.
- **D-898** A sealed backing records its physical cache colours once. This set
  stays local to the machine and is rebuilt from the allocated frames on load.
  Restore shares the backing only within the child's colour grant. During one
  exclusive mapping run the leaf table remains valid until the next 2 MiB
  boundary. Each leaf still checks its frame, rights, vacant slot and charge.
- **D-899** Compare one saved memory page per request. Process ordinals and
  virtual addresses remain usable across rekeying and physical relocation.
  The caller needs inspection rights on both snapshots. The kernel reports
  the count and first position of changed bytes. Live ring, data and clock
  mappings have no comparable saved memory object. Store receipts grant
  restore only.
- **D-900** Compact zero lines after page deduplication so dictionary references
  keep their original offsets. A compact chunk saves at least one 64-byte line,
  enough for its trailer and the stream footer. Forward compaction and backward
  expansion each need one chunk of scratch. The kernel sizes the allocation
  from its receipt before taking any length from the device.
- **D-901** Select SHA instructions for whole blocks only when every processor
  in the frozen set supports SHA, SSSE3 and SSE4.1 with isolated extended state.
  A stream can migrate during compression. Preserve its live vector registers
  and keep buffering, padding and the scalar fallback in `bedrock-sha256`.
- **D-902** A descendant spawn may back a local executable copy with the
  ancestor's sealed frames after the direct-map flush and only within the
  child's colour grant. Keep the full copy reservation and debit the original
  quota for each distinct child object as in D-770. Its aliases retain one
  local object. The last release returns the debit and drops the source
  reference after shootdown. The ancestor keeps its own charge until the
  last reference goes. Ineligible objects take the physical copy path.
- **D-903** On a full data block, expand the SHA-256 schedule once for the
  block and the image. The two chaining states and final padding remain
  independent. The last partial block includes its zero padding only in the
  block digest. A world read can prefetch the second root or data through
  the published tail. A metadata reference alone requests one block.
- **D-771** A process handle names the observation in the spawner's world and holds it strongly.
  `Wait` registers in one of 4 slots under the lock the status is written under, so an ending
  after the check answers it; waiters are answered after the teardown's pin of the observation's
  world is released. A pending wait holds its own strong reference, so closing the last process
  handle leaves it registered and it is answered exactly once; whichever of the answer, a cancel
  or the ring's abandon settles it gives back its slot and that reference.
- **D-866** The reaper counts a thread out after its record and stack have gone. Counting
  at unbind let a parent observe exit and immediately hit the child's one-thread limit on
  replacement. A borrowed record rejoins the queue as a thread. Once the last record goes,
  an unfinished teardown rejoins through the process itself. This keeps the charge until
  removal (D-754) and keeps publication at the start of process teardown (D-771).
- **D-772** A code quota handle names a world's quota weakly, with `TRANSFER MODIFY`, and enters
  only that world or an ancestor, as a world handle does. `MemorySeal` with flag bit 1 seals for
  execution against the quota in `second`.
- **D-773** An executable `Map` carves its range out of a `Reserved` record, whose remainders stay
  reserved; a refused fill makes the reservation whole again. `Unmap` of an executable record
  leaves its range free, not reserved. `Reserve` places a range aligned to 2 to the power of its
  flags in pages, at most 9.
- **D-774** A staged space whose last reference goes while it holds records is cleared by the
  reaper, one queued collection per world; one already spent or cleared ends at once. A dying
  world clears every staged space at `ClearSpaces`, before its objects end.
- **D-775** The kernel spawns the loader by copying the loader module and each image module into
  fresh objects of the root world: the loader sealed for execution against the root's quota and
  mapped whole at `address::LOADER`, entered at its first byte, and each image sealed read-only.
  Its bootstrap endpoint has no peer and holds the one message the kernel writes. Rejected for
  now: adopting the module frames in place, which needs every module handed over as owned frames.
- **D-776** Shipped boot starts the flat loader, which stages static ELF at its linked addresses.
  `Reserve` accepts an optional fixed address and retains seeded placement when the address is zero.
  Bootstrap minor version 1 places exact image byte counts between the roles and arguments, so the
  loader bounds reads by the file size even when the backing object is rounded to a page. Relocation
  remains separate because the first witness links as a static executable. The kernel's ELF path
  is limited to self-test fixtures.
- **D-777** The flat loader starts the supervisor as an entry mode of `witness.elf` and passes the
  image and the code quota through its bootstrap endpoint. One ELF supplies the supervisor and the
  child behaviours, so the build produces one linked witness image. The supervisor drives spawn,
  wait and world teardown through the native ring. An arena refusal names the `ProcessSpawn`
  operation so a refusal during staging cannot stand in for a refusal in the child world.

## Storage

- **D-868** The durable VirtIO writer submits each receipt's payloads together on one
  queue and rotates queues between batches. The writer waits for the whole batch
  before the data flush. Splitting one durability unit across queues added doorbells
  and completion wakes to a single writer with no independent work to overlap.

- **D-865** Mount an immutable root beside the selected controller under the storage
  lock. Carrying it inside every candidate overflowed the guarded boot stack in debug
  discovery. One raw-access check now excludes both fresh queue grants and controller
  readmission throughout a mount, including while a reader borrows the root.

- **D-862** A same-owner successor with data must extend the allocation tail and name a
  newly allocated index. A surviving empty successor after a damaged ownership transition
  must restore redundancy before reuse. A valid checksum alone cannot establish either
  property.
- **D-863** A separate read-only boot on a provisioned extent fixes the mounted root
  for its lifetime. The boot world owns digest lookup. A derived handle can cross worlds
  and carries all 32 digest bytes in the existing transit slot because no origin count
  is needed. Image operations use the existing charged file worker. The same controller
  refuses raw queue grants while it holds this view.
- **D-872** A read-only mount authenticates the active index root before issuing a store
  grant. An image open authenticates its manifest root before issuing an image handle.
  Both checks are bounded to their respective root blocks. Range reads verify each
  manifest branch and payload chunk as they use it.
- **D-864** The mutable tmpfs client and server share a typed codec for the existing
  packet format. Validate a request before changing the namespace and interpret each
  reply against its request. The connection owns the instance.

- **D-856** The controller and its fenced lanes share the queue arithmetic and completion
  decoder in `nvme-queue`. Keeping register access and command construction outside that unit
  lets Verus check the executable transitions without a model of the controller.

- **D-848** Keep the selected NVMe requester's PCI command lease after verifying its
  installed word. A new root grant may recover a timed-out read-only controller only
  after verified quiescence and revocation of every old lane. Fence the requester,
  repeat the original admission, compare both Identify digests and read block zero.
  A failed attempt consumes the retry. Neither writable media nor protocol faults
  take this path.
- **D-882** Reserve optional NVMe queue pairs when boot selects the controller. If
  the reservation fails, the primary storage path stays available. Grants use the
  controller's reserved queues and the client's own DMA pages. After verified
  shutdown and drain, readmission clears and reuses the controller's queue memory.
- **D-849** Validate every DMA mapping owner before revoking any page of a loan.
  Clear the entire batch and drain once. A failed drain retains the entire batch.
- **D-853** Mix each tmpfs open ordinal with an independent per-instance mask.
  A failed lookup consumes no ordinal. Check stale tokens against live files on
  both sibling endpoints. The endpoint remains the namespace authority.
- **D-850** Mutable tmpfs shares one fixed byte arena across all file slots in a
  world. Moving the suffix after a size change bounds worst-case work by the
  world's byte quota and leaves no per-file allocation or free list.

- **D-854** A blank first root alone cannot authorize an initial claim. The second
  root must also be empty or contain only the header or checksum sector of the exact
  initial root for this owner and extent. Other damage to both roots blocks a claim.
  Opening an extent never repairs it.

- **D-844** The cold boot check anchors execution to the flat loader in the boot image.
  Its SHA-256 selects the stored object and every byte must match before launch. A cloned
  image with one changed byte exercises chunk sharing but is never executed. A crash
  between the two D-833 ownership commits can leave valid roots for different owners.
  The successor must durably retire the old root before the next payload allocation.
  Reading the new empty namespace needs no repair write.

- **D-843** Root grants a driver world one NVMe queue, one contiguous range of native
  blocks and 32 client pages. The kernel builds the commands so the driver cannot submit
  another LBA or redirect DMA. The first successful use binds a process and generation.
  Process exit closes the lease before record reclamation. Submitted reads debit the
  current service payer through the same ancestor index as file service, even if the
  controller subsequently stops. Unsubmitted and rejected batches cost no sectors.


- **D-831** Writable NVMe admission requires the QEMU TCG `WZNS` boot handoff for the selected
  PCI function, the `BEDROCK-STORE` controller serial and the exact scratch partition table.
  Native 512-byte and 4096-byte writes draw from a dedicated device-read-only DMA page.
  Each write invalidates the cached read range. A successful store step ends after NVMe Flush
  where required, normal shutdown, verified controller disable and DMA revocation. The normal
  FAT32 boot keeps its read-only path. The QEMU check provisions and inspects disposable images.

- **D-832** The NVMe controller asks for four additional queue pairs when its advertised queue
  depth can hold a batch of 32 with one entry left unused. Each lane owns a pair of DMA queues and
  reads into client pages mapped for device writes. An LBA interval bounds a lane. Each batch
  publishes one submission tail and rings one completion head after accepting every command ID.
  Incomplete or unrecognized completions stop the controller before any affected frames can
  return. A settled lane drains the client's mappings and lends the idle pair to the next
  generation. Lanes poll their own completion queues, sharing the controller lock for doorbells.

- **D-833** A single lease holder writes a bounded NVMe partition in 4 KiB store blocks. Images
  use the SHA-256 of their bytes. A copy-on-write index deduplicates chunks within an owner, and
  checksummed manifests verify the chunks named by an image. Data and metadata reach stable
  storage before the alternating root is written and flushed. Reassignment publishes empty roots
  for both slots before reusing the extent, so old digests are unreachable and unwritten chunks
  read as zeros (D-748). Released capacity is reclaimed by reassigning the whole range.

- **D-827** Mutable tmpfs is a bounded ring 3 service in each client world, rather than a
  mutable kernel VFS backend. Its endpoint is the authority for that namespace; file tokens have
  meaning only on that endpoint. Fixed capacities and an explicit per-world byte limit bound both
  memory and work. A world pays for its server's copied stack pages, and killing the world reclaims
  them. This keeps writable storage and its lifetime out of the kernel while FAT remains read-only.

- **D-818** A file turn costs the number of 512-byte sectors submitted to hardware, at least
  one for cached or metadata work. Charge the entire ancestry in a device index separate
  from CPU time. One directory sector or component bounds each lookup turn. Equal turns
  alone rewarded long seeks and creating more queues.
- **D-819** Translate the FAT sector view to 512-byte or 4 KiB NVMe blocks. Bound commands
  by Identify Controller and the 128 KiB transfer buffer. Retain the last completed range
  on this read-only namespace, so eight adjacent sectors can share a native read.
- **D-820** On the fenced scratch disk, alternate two receipt slots after flushing each batch,
  then flush the receipt before success. A connection generation cannot decide the outcome of
  an earlier write. A replacement validates both identity and payload before accepting it.
- **D-821** A single fenced writer publishes a checkpoint by predecessor and content identity.
  Two root slots and room for two full generations let a crash leave the current root usable.
  Stabilize visible writes before recycling any chunk. The client restores its state and folds
  the committed tail, so a checkpoint can lag receipts without repeating device effects.
- **D-08** WizFS is copy-on-write, checksummed and snapshotting, designed once behind the VFS with
  snapshot ids in the key, checksums beside pointers, one ordered journal and designed-in scrub and
  repair, its format in a host-tested `no_std` crate. It is built on the object store, with crash
  injection and a repair tool before the format freezes (D-73).
- **D-169** Storage is one NVMe controller with one I/O queue pair, polled and read-only, because
  NVMe is the only freely specified controller QEMU and VMware both present; queue size, stride and
  timeouts come from `CAP`, and every poll is bounded. A namespace must use 512-byte blocks with no
  metadata (D-196).
- **D-170** The first filesystem is read-only FAT32 in `libs/fat32`, generic over its `Sectors`
  trait, allocation-free and 512-byte only. A chain is bounded by the volume's cluster count and a
  directory walk by the clusters that can hold 65,536 entries with a cycle check, so ring 3's offset
  cannot choose the kernel's work (D-238, D-352).
- **D-171** The VFS abstracts directories and dispatches by enum, and `libs/path-walk` resolves `..`
  lexically and cannot ascend; absolute paths, escapes and over-long names are refused. tmpfs and
  devfs are the other backends, and a devfs `Device` is a `Node` variant that `vfs::read` cannot
  take (D-172).
- **D-188** An NVMe command with an uncertain outcome is resolved by clearing `CC.EN` and observing
  `CSTS.RDY = 0`, or else every queue and buffer frame is withheld for ever. DMA ownership is one
  linear `Idle`, `Reserved`, `InFlight` transaction, and ringing the doorbell consumes the borrowed
  `DmaPublication` (D-339).
- **D-784** NVMe owns one direction-limited transfer page for Identify Namespace and reads.
  Admission installs the page alongside the admin queues before bus mastering. Commands reuse
  the page without taking the IOMMU lock. A verified controller stop revokes and drains all
  mappings, and uncertainty retains the affected frames.
- **D-199** Storage selection holds a function, its windows and its mapping as a lease, committed
  after a smoke read or retired by exact rollback; the next controller is tried only after complete
  retirement, and a stop that cannot be verified ends fallback.
- **D-200** `RingEnter` only validates and admits Read and OpenAt; one kernel worker fed by a fixed
  eight-slot queue does the VFS and device work, and a full queue answers `STATUS_NO_ROOM`. OpenAt
  reserves its handle and copies its path at admission and the worker installs through that
  reservation, because a FAT mount may take a `ThreadLock` that trap context refuses (D-381).
- **D-778** `ReadDirectory` uses the file worker and requires `ENUMERATE`. The caller holds an
  opaque authenticated continuation bound to its world and directory. The worker walks one FAT
  sector per request and retains the cluster-cycle check across calls. This avoids a new stateful
  kernel object per scan and repeated walks from the directory root. The loader grants the mounted
  FAT root to the supervisor with enumeration authority.
- **D-809** File work has eight queued slots per world in one arena frame held only while the
  FIFO is nonempty (amends D-200). A global FIFO let one program deny admission to unrelated
  worlds. The worker takes one request per ready world per pass. It checks the pending operation
  under the world's work lock so cancellation can release an unclaimed request exactly once.
  No operation holds that lock over device work.
- **D-811** A worker turn bounds a FAT file seek by table reads. A large offset could otherwise
  tie up every world's file service. The running request keeps its FIFO slot and frame until
  completion or cancellation, so yielding needs no allocation and cannot lose a race to a new
  submission (amends D-809). The worker keeps the two chain positions across turns and discards
  both sector buffers each turn. The read buffer stays untouched until the seek finishes.
- **D-970** The image store's manifest pages, index pages and chunk placement sit in
  `store-publication` beside its allocation, and reach the disk through a `Blocks` trait. Its
  contract says which blocks a verified page has named, so the proof can require that of every page
  written. Marking `image-store` itself for Verus would have needed SHA-256 and the caller's image
  source inside the proof, or a second exclusion beside `fmt`.

## Devices

- **D-858** A queue object's mapper lock also protects the loan target. Preparation closes
  foreign admission until the device is ready. Retirement closes it before the next loan,
  which requires every previous claim to have cleared its flush. The owner's mapping and
  ordinary shared objects keep their existing rules. This removes the gap between checking
  for a live mapper and changing the loan generation.
- **D-859** Negotiate event indices on VirtIO block when offered. Publish the event threshold
  before the available index. This avoids legacy notification suppression that read the
  device-write-only used page in QEMU. The used index remains authoritative.
- **D-860** The write client starts its replacement in a fresh world while the old driver
  runs. It withholds the loan, connection generation and replay instructions until teardown.
  This removes process construction from the pause without moving either timestamp or
  giving two drivers the same queue.

- **D-779** Boot passes the framebuffer console and keyboard as handles within the root world.
  `WriteConsole` copies bounded UTF-8 at admission and renders on the worker. A single keyboard
  capability delegates the existing queue to the terminal, so the kernel and user readers cannot
  compete for a keystroke. The terminal receives `READ` without `TRANSFER`. Teardown restores the
  boot echo path, and the poller wakes an outstanding ring read when text is ready.
- **D-39** A port claim reserves the whole width its accesses drive, claims are permanent and taken
  all at once through `PortSpace::reserve_all` (D-138), and `wost` exposes one typed claim per fixed
  device with the port numbers only there (D-351).
- **D-48** The console scrolls from a RAM shadow of the framebuffer once one is attached, so the
  device is not read, and maps the framebuffer write-combining through PAT entry 1 with exactly one
  alias (D-50).
- **D-49** A device window is mapped by `map_device`, uncached and never executable, into a
  `DeviceMapping` that is the only way to an `MmioRegion`. ACPI is hostile input parsed by
  `libs/acpi-tables`.
- **D-168** A driver claims a PCI function through CF8/CFC configuration access, and the claim mints
  one non-duplicable authority bound to registry, address and generation that every decode,
  bus-master, command and BAR transition borrows (D-265). BAR sizing is one restored transaction in
  `libs/pci-config` (D-187); memory decode follows a `MAXPHYADDR`-checked, page-rounded admitted
  range and a fresh BAR readback, and bus mastering consumes a fresh disabled-controller observation
  (D-278).
- **D-785** PCI capability discovery uses the conventional list and probes BARs under a temporary
  function lease. VirtIO selects memory-backed regions for its modern transport and checks them
  against the probed bounds, including MSI-X ranges in the same BARs. Boot discovery returns the
  lease before storage selection claims siblings. It reports a transport only after that return.
- **D-787** VirtIO boot discovery negotiates the modern interface over the validated common
  BAR with bus mastering fenced. It checks the required queues and their notification ranges,
  then resets the device before returning the lease. Queue ownership begins later, with the
  driver's DMA domain.
- **D-788** The boot probe reads one sector from a VirtIO block device using a temporary VT-d
  domain and `ACCESS_PLATFORM`. Split-queue inputs and outputs occupy separate direction-limited
  frames. The probe verifies a device reset before bus-master admission and fences and resets the
  device again before revoking those frames. This leaves the domain available for NVMe.
- **D-789** A remapping unit holds up to eight requester domains. One bus context page serves
  all active functions on that bus. Each function has its own second-level tables and domain
  ID, and a fresh software identity keeps old DMA segment tokens from matching a reused slot.
  Only upstream bridges have shared PCI leases. A bridge lease returns once its last dependent
  domain retires. The VirtIO boot probe runs while NVMe keeps its own domain (amends D-369 and D-788).
- **D-179** `libs/ps2-keys` decodes scancode sets 1 and 2, and the set in use is read off the
  arriving bytes by `SetProbe` (`F0` means set 2, a non-reply byte above `0x83` means set 1),
  because both the configuration byte and the identity reply lie on real machines; bytes are held
  until a decisive one arrives (D-239).

- **D-933** The box manager, monitor and drivers are one ring 3 binary of their own, placed on the
  image under the witness's file name, so neither the kernel nor the flat loader changes. More
  behaviours in the witness would make every gate boot carry Linux staging, and a second module name
  would add a boot contract for one check.
- **D-934** The manager maps the sealed images into a box's space at spawn. A sealed object cannot
  cross a channel into another world, and a shareable one would put a foreign mapping in the
  snapshot, which refuses it. Reading the disk over the channel would copy every sector twice.
- **D-935** What a box answered reaches the check as the exit status of a program that does nothing
  else, in a witness world. The kernel already records exits, so no record kind and no way for ring 3 to write
  the serial log is added. The status has room for only 32 bits of an identity, which is enough to
  tell seventeen apart.
- **D-936** Every guest keeps one Ethernet address and the manager rewrites it per box. Changing the
  address inside each clone would need the guest's cooperation before its first frame. The manager
  passes only IPv4 and ARP, the protocols whose addresses it rewrites.
- **D-937** The manager and the monitors poll their channels once a millisecond while busy. A ring
  holds eight pending requests, too few for a read on every box, and `GuestRun` does not end when a
  message arrives. A halted monitor waits on its read instead. The cost is up to a millisecond on
  each hop of a frame.
- **D-938** A trust group holds any number of boxes and each box belongs to one group. The common
  image is the only state groups share, and it is taken before the first command. Allowing one box
  for each group would refuse the copy of a running box that its own group asks for.
- **D-939** An order is a fixed 56 bytes under HMAC-SHA256 with one shared key and one rising
  sequence. A signature scheme would let the machine hold no secret, at the cost of a public-key
  implementation, and a nonce exchange needs a listener. Both can wait for Phase 13.
- **D-940** The network driver's pinned thread takes over the process's ring, since only a pinned
  thread may notify the device. Passing frames between two threads would add a second copy and a
  queue between them.
- **D-941** A periodic timer tick waits a whole period after the guest ends the last one, and ticks
  it was too slow for are dropped. Linux ticks a thousand times a second while it boots, and under
  nested virtualisation one tick's port accesses can take longer than that. Delivering every tick
  on time would leave such a guest nothing but ticks. Linux keeps time by the counter once it is up.
- **D-942** Run a guest only on a processor with enhanced IBRS, which keeps the guest's ring 0 from
  steering the host's branches. The kernel is built without retpolines, and a barrier on every exit
  would cost more than the exit. Branch history is cleared on each exit, and switched off for ring 0
  at boot where the processor offers it.
- **D-943** Amend D-931 and D-932. `world-check` needs `--kvm`, and boots each block size up to five
  times, judging each of the sixteen clones and the resume by its best boot. A hosted machine's
  hypervisor takes the processor away without telling the guest, which counts as time the clone
  used and can only lengthen it. A clone that is slow every time still fails. `world-probe` runs the
  same worlds under TCG and judges no time.
- **D-945** A snapshot or clone the kernel refuses for a shortage refuses the order, and any other
  refusal ends the box that was copied. The statuses cannot name a culprit, but a monitor that only
  runs its guest never causes the others, while a shortage can come from valid orders alone. The
  manager also refuses a copy or an image that would leave it under 1024 frames, because a guest
  chooses how much memory its image takes and a report needs some. A reservation for reports would
  need a world that spawns them itself.
- **D-944** Amend D-941. After a tick the guest has as long to itself as it took to serve that tick,
  counted until it unmasks the line. Linux ends the interrupt first and unmasks the line last, so a
  period counted from the end can pass inside the handler. The rule holds for one-shot ticks too,
  which are never dropped. A box boots with `loglevel=5`, since each printed character costs exits.
- **D-950** The kernel holds one spare device for guests, the first function in enumeration order
  that passes a fixed rule. An NVMe controller counts as spare only when it comes after the one
  storage chose. A device is granted to a world under a generation by a ring operation, as the NVMe
  and 82574L functions are, so no new object type exists. A list of devices waits for a machine
  that has two to hand over.
- **D-951** A device that a guest owns must have MSI-X, whose table the kernel keeps on pages that
  the guest cannot reach. The vector mask and pending bit hold a second message without loss. Not
  every device can mask MSI, so a function with MSI alone is refused.
- **D-952** A device's DMA domain links the guest's nested tables below the top level instead of
  building a second set. The processor and the device then cannot disagree about a page, and the
  attach costs no table memory. The tables are on loan while the domain lives, so nothing changes
  them, and an uncertain retirement keeps them with the frames.
- **D-953** The device's registers sit at a guest address that the ABI fixes, `0xe0000000`, and
  such a guest has at most 3 GiB of RAM. The monitor then passes no address that the kernel must
  check. The window ends below `0xfee00000`, where the remapping unit takes a DMA write for an
  interrupt.
- **D-954** The guest sees no capabilities and takes the device's messages as a legacy interrupt
  that is latched once for each message and drops at the acknowledgement. The platform has no APIC,
  so Linux could not program a message anyway. A driver that needs one vector for each queue, as
  virtio does, cannot use a device this way.
- **D-955** A guest can make its device write to the interrupt route that the kernel gave it, and
  no mask stops that. The handler takes bus mastering away after eight messages without a run of
  the guest between them. A correct device sends at most two, one before the mask and one already
  on its way, so the bound costs it nothing.
- **D-947** Extend D-955. A guest whose monitor runs it in a loop takes every message at once, and
  the handler then costs the processor that the route names more than the guest pays. The handler
  also takes bus mastering away above 25,000 messages in 100 ms. Each message that a guest takes
  costs an exit, a return to ring 3 and an entry, which does not fit in 4 us with the mask and its
  release, so a correct device should stay below that. Holding the mask longer would not stop
  forged writes.
- **D-948** A device behind a bridge is spare only when the bridge is alone in its slot. The
  functions of one slot may forward requests to each other below the remapping unit. Reading their
  access control capability would admit more devices, and waits for a machine that needs it.
- **D-956** The spare NVMe controller in `box-check` proves the mechanism, because QEMU gives it a
  function level reset and Linux drives it by a legacy interrupt. Alpine's initial file system
  lacks the NVMe module, so the module input is its module image. The host's `unsquashfs` reads it,
  which costs a build tool but no decompressor in `xtask`. The Workstation machine has no spare
  controller, so its orders leave these boxes out.
- **D-960** Without a VirtIO block device the box media is a file on the NVMe volume, read through
  `OpenAt` and `Read`. A fenced NVMe driver world would need a second queue owner for one sequential
  read. The kernel returns 512 bytes a call and follows the cluster chain from its start each time,
  so the volume has 64 KiB clusters, at the cost of a 4 GiB namespace. Larger reads would change the
  native ABI for one check.
- **D-961** The loader passes the supervisor traversal of the boot directory, and the supervisor
  passes the terminal enumeration alone. The manager opens its media through that handle, and the
  terminal only lists names.
- **D-962** The 82574L accepts every unicast frame. Each box has its own Ethernet address.
  Filling the device's address registers as boxes come and go would add a native call for one
  caller, and the manager already drops frames for addresses no box has.
- **D-963** The box machine for VMware runs the shipped kernel, which already admits VMware's
  processor identity. Its qualification rebuilds the expected reports from the media and the stored
  peer address, so the generated directory holds no list of answers that could be edited to pass.

## DMA isolation and PCI

- **D-867** Earmark DMA segment descriptor blocks and any multiqueue control pages when
  creating a client queue object. The descriptor run needs no contiguous arena allocation.
  Lending moves its owners together, and VT-d keeps the single data-queue publication wait
  and the complete-set retirement check across all blocks.

- **D-861** On domain retirement submit interrupt-entry invalidation, context invalidation
  and a draining IOTLB invalidation in order with one final wait. No intermediate result is
  consumable. Retain route ownership and frames until completion and boundary readback.
  A timeout cannot turn an uncertain retirement into a reusable grant.

- **D-828** VirtIO network negotiates automatic receive steering when a device and the client
  can supply more than one queue pair. Each pair receives one source-validated MSI-X route
  to its processor. A bound process creates the pair's thread on that processor, and the
  first producer to notify owns both doorbells until the generation retires. The control
  queue uses separate kernel DMA pages, and admission waits for the exact queue-pair
  acknowledgement before lending any doorbells.

- **D-829** Each network throughput sample boots one QEMU device and uses four pinned
  producers in each execution mode. The kernel executor retires the device before the
  fenced process starts. The host checks all batch-32 traffic in both directions over
  isolated TAP lanes. The measured process posts fresh receive buffers before it is
  killed. The host verifies one further batch per lane when the replacement reconnects
  the same client loan. Three paired samples must produce a median fenced throughput
  within ten percent of the kernel.
- **D-874** In the four-pair comparison, verify reply identity by lane, round and member.
  Each batch still requires every frame exactly once, with every byte checked. The order
  in which receive descriptors complete does not determine frame identity.
- **D-878** Poll both VirtIO network used rings after publishing the transmit tail. Wait
  on the prepublication sequence only while a ring is incomplete. A completed batch
  needs no interrupt wait.

- **D-839** The VirtIO block witness submits address queries for all attached shards as one
  stream of ring batches. Each query retains the same process and generation checks; filling the
  ring reduces the number of kernel entries during connection (amends D-813).
- **D-813** The ring 3 session batches only inline VirtIO queue address queries. Each query
  still names a driver generation and has its own token and result. The session consumes the
  complete batch before reporting a refused query. A deferred operation runs alone so it never
  needs a reorder buffer or a second owner of the completion head.

- **D-851** Give the 82574L a combined publish and wait call. Both tails must be in
  range. A wait alone never writes a tail. The combined call examines only the final
  descriptor status of each ring, with the same generation and CPU check after each
  sleep. The driver consumes and verifies the frames.
- **D-889** The combined 82574L exchange watches the interrupt sequence briefly before
  parking. On QEMU about half the batches woke a sleeping worker, with wake and dispatch
  together often costing 40 us. Allow half that time once per batch, capped at 256 pauses
  if time stalls. No lock is held while polling. A late completion uses the existing wait
  queue and deadline. An interrupt only prompts another checked read of the final descriptors
  (D-851). Polling until completion would occupy a processor for a stalled peer.
- **D-946** Amend D-842. `e1000e-check` boots three times and takes the median of all twelve
  ratios. One boot's four samples vary by more than the band on a shared host, and the VirtIO
  comparisons already use three boots. The band stays at ten percent either way.
- **D-972** Amend D-946. `e1000e-check` boots fifteen times. The medians of three boots on ten
  hosted machines still spread by about five percent around 1.05, so one run in six left the band
  with the fenced driver the faster. More samples narrow the spread. A wider or one-sided band would
  have hidden a slow kernel baseline. The check takes a minute longer.
- **D-973** Correct the measurement in D-972. Fourteen hosted runs of fifteen boots have medians from
  0.92 to 1.04 and one of 0.99 over all 840 samples, so the two paths are even and the lean to 1.05
  was chance. Of the seventy groups of three boots inside those runs, five leave the band.
- **D-842** The 82574L comparison uses the same controller and exchange code for both paths.
  It serializes one active queue pair across four pinned workers per mode. Each worker
  exchanges eight warmup batches and 256 timed batches of 32 frames with one isolated peer.
  The harness compares the two samples for each processor and requires the median throughput
  ratio to be within ten percent. This controller has two hardware queue pairs.
- **D-841** The root chooses the completion processor when attaching the 82574L. A bound
  process can start a thread on that processor using its generation. Tail writes and
  interrupt waits require the bound process on the selected processor.
- **D-836** The 82574L uses legacy receive and transmit descriptors in client memory.
  Both descriptor pages need device read and write access. Transmit payload pages grant
  device read access and receive payload pages grant device write access. One exact-requester
  remapped MSI-X vector wakes the process that bound the generation. The kernel keeps the PCI
  lease and register mapping. It fences and resets the function before retiring the domain.

- **D-807** VirtIO network uses one remapped completion vector for both queues of a receive and
  transmit pair. Used rings distinguish their completions. The client owns the rings and frame
  buffers, and each page grants either read or write access to the requester. A queue pair uses
  32 full-size frame slots in each direction. Event-index notification keeps suppression
  updates write-only for the device on the used-ring pages.

- **D-806** A bound VirtIO block producer can notify its shard and wait for its interrupt
  through synchronous calls, so producers in one process can work independently. Both calls
  use the existing generation and process checks. Each benchmark sample uses four producers in
  each execution mode on the same read-only device in one QEMU boot. The host reports every
  sample and checks the median paired throughput ratio (amends D-799 and D-805).

- **D-805** The VirtIO block benchmark image starts four scheduled kernel workers on the
  read-only device. Each worker holds one DMA queue and uses source-validated MSI-X with the
  shared batch code. Timing begins after every worker is ready, ends at the last completion,
  and requires activity on all four processors. The benchmark retires the same device lease
  before the ordinary loader starts.

- **D-804** A VT-d domain clears its root before publishing the context and clears each child
  page before linking it into the tree. The remaining arena pages stay unlinked until allocated.
  Noncoherent walks flush each cleared cache line once before the page is published (amends D-797).

- **D-803** A VirtIO block shard posts up to 32 requests in a 128-descriptor split queue. Two
  control pages hold the rings, request headers and statuses. Four device-readable and four
  device-writable payload pages keep the DMA directions disjoint. One doorbell signals each
  published batch. The driver validates every used descriptor head and status before reusing batch slots
  (amends D-794 and D-799).

- **D-802** The scratch client keeps the latest acknowledged batch and the pending batch in two
  alternating journal pages. It prepares the replacement address space while the current driver
  runs, and starts the replacement after killing the driver with a batch outstanding. The client
  measures from the kill request to the replay FLUSH acknowledgment. The host checks the latest
  acknowledged contents of each scratch sector after the run (amends D-801).

- **D-883** Durable receipts and their replay use a versioned record with a kind, a nonzero stream
  sequence and length-delimited bytes. The scratch writer stores a block commit with the batch
  number and payload digest. It keeps two alternating sectors, checks every copy of a receipt
  against the sector and expected digest, and accepts the original receipt encoding on recovery.
  The checkpoint extent, flush ordering and commit point stay as in D-820 and D-821.

- **D-801** The write-recovery witness uses a fresh raw disk named by a QEMU-only PCI requester
  handoff. The writable attachment requires explicit root consent and FLUSH support. Write intents
  live in client memory shared read-only with the driver and outside the DMA mappings. The client
  advances its acknowledged position after FLUSH, and replacement replays the remaining intents
  in order.

- **D-800** A VirtIO connection lends the notify BAR to `wost`, which exposes aligned 16-bit
  doorbells by queue number. A distinct register has its own lock, and queues sharing a register
  serialize at that register. Process and generation checks use the same lock as the store.
  Retirement withdraws all queue routes and takes their locks before returning the BAR for reset
  (amends D-799).

- **D-799** VirtIO block configures one split queue per available processor up to the device's
  negotiated queue limit, its MSI-X entries and the client's loan. Each queue uses separate pages
  and a requester-validated MSI-X entry addressed to that processor. Completion sequences are
  per processor. One bound process owns the shard set, and retirement drains all of it before
  returning the pages or admitting a replacement (amends D-794 and D-798).

- **D-798** Each live VT-d domain can publish one fixed x2APIC interrupt route with exact
  requester-ID validation. The kernel programs and masks MSI-X through the PCI lease. Retirement
  masks the device and invalidates the route before reusing the slot. VirtIO block sends ring
  wakeups to the bound process, and the used ring remains the authority for completion.

- **D-797** Unmap and mapping rollback unlink empty second-level tables from the domain tree.
  Their slots are reusable only after the unit invalidates its paging-structure caches and drains
  DMA through queued invalidation. The root stays allocated until the requester is retired.

- **D-796** Bedrock installs an empty DMA root and deny-all interrupt table per DRHD before
  discovering PCI topology. A single default unit proves segment-zero coverage alongside the
  explicitly scoped units. The single-unit platform attestation remains accepted. The sealed
  topology binds each live requester to its explicit unit or to the default. Unresolved or
  ambiguous routes close admission, and every unit must attest its boundary before interrupts
  start. A bridge lease remains live while any unit has a domain below it (amends D-372 and D-389).

- **D-795** PCI configuration switches to ECAM on admitted segment-zero MCFG windows before any
  function claims exist. The kernel compares requester identity, command and bridge topology
  against CF8/CFC, which established the early DMA fence. One PCI registry serializes both
  backends. A rejected table leaves legacy configuration in use.

- **D-794** The root supervisor loans two shareable queue pages to a read-only VirtIO block
  connection. The kernel keeps its PCI lease and exposes only queue addresses and a doorbell
  to the bound process. Process exit or world teardown closes the generation, fences and drains
  the requester before returning the loan. If retirement is uncertain, the device is quarantined
  and the last CPU holder detaches any retained DMA page.

- **D-793** The VirtIO block probe reuses the root world's queue pages across a fenced reset.
  If retirement fails, the pages become device-owned after their CPU mappings retire. The
  allocator keeps each frame taken while the world's used and reserved counts fall together.
  This lets a world dissolve even when DMA may still reach one of its former pages.

- **D-792** A fenced requester can retire its domain with the complete set of live DMA segments.
  Segment ownership returns only after context invalidation and DMA drain complete. If device
  reset cannot be confirmed, the PCI lease stays quarantined even after a successful DMA drain.
- **D-824** Stage the outbound and inbound segments of all VirtIO queues under one unit
  lock and wait once for the IOTLB invalidation before enabling bus mastering. On refusal,
  clear only the new prefix and drain it together. An uncertain drain retains that prefix.
  A segment already mapped at the time of refusal keeps its original owner.
- **D-791** A remapping unit enables queued invalidation during takeover and keeps it enabled.
  One synchronous queue serves context, IOTLB and interrupt-entry invalidations. A submission
  completes when its wait descriptor writes status and the head reaches its tail. Revocation
  drains DMA reads and writes before frames or domain IDs return. Queue uncertainty closes new
  admission and retains the affected allocations (amends D-357).
- **D-357** The storage controller runs behind a kernel-owned Intel VT-d domain that identity-maps
  only frames a live `DmaSegment` owns, and `admit_bus_master` requires that function's `DmaDomain`
  proof, which the admission spends (D-360), and first enables bus mastering on each bridge above
  the function (D-462). Without a usable unit storage does not start; the unit
  invalidates through its registers, flushes table lines when it lacks `ECAP.C` and draws its tables
  from one owned arena (D-358). No firmware RMRR is supported, so firmware bytes never become
  mapping authority (D-388).
- **D-367** VT-d mapping takes a `DmaSegment`, and once a translation may exist any failed map,
  unmap or invalidation retains the segment. Revocation completes a drained global invalidation
  before frames return (D-383), live entries publish by one qword store and NVMe mappings carry
  direction (D-387), and published tables and mapped segments keep their frames when dropped
  (D-433).
- **D-369** A rejected storage candidate clears and reads back Bus Master Enable before trusting the
  controller's stop, invalidates every queue segment before a frame drops, and never restores
  inherited BME: a transition that clears it never writes the original word back (D-462). A
  unit-wide write first fences every requester its DRHD declares, from a bounded
  inventory, and drains reads and writes (D-370).
- **D-371** DMAR authority comes from one sealed `PciTopology` probed over every bus, device and
  function before enumeration: bridges form a single-parent tree with nested intervals, a hierarchy
  scope covers only proved descendants, and a malformed scope invalidates the whole DMAR.
- **D-372** Interrupt remapping is mandatory: one DRHD must cover every present function, an empty
  EIME table denies every device interrupt, and a non-duplicable isolation proof gates bus-master
  admission and the first `sti`, because a hostile MSI could otherwise inject a privileged vector.
- **D-389** The sole segment-zero unit is taken over once per boot, before the first topology read,
  and only when whole-segment coverage is proved statically and no RMRR applies. It starts with an
  empty root and a deny-all interrupt table, translation is never disabled afterwards, and firmware
  TE, QIE, IRE or CFI left on refuse the takeover.
- **D-390** DMA safety is a boot-handoff contract: a checksummed `WZDH` ACPI table, accepted only on
  the CPU-identified QEMU TCG or VMware platform, attests CF8/CFC reach, static requesters and
  quiescence, and bare metal refuses. The kernel's first act clears and reads back Bus Master Enable
  on every function before memory initialization; VMware's 440BX host bridge is kept as a
  non-requester and its PIIX4 ISA bridge is fenced by masking both 8237 controllers (D-392, D-426).
- **D-905** Amend D-390 for the opt-in VMX smoke image: admit only the exact QEMU/KVM
  `KVMKVMKVM` hypervisor leaf with the same strict `WZDH` machine. The launcher enables no Hyper-V
  extensions, so KVM's signature remains at leaf `0x40000000`. The ordinary and release images
  still refuse that platform. A separate KVM launch requests host VMX and exercises one guest exit;
  it cannot substitute for the TCG phase gate or VMware qualification.
- **D-931** `world-check` judges a clone by the processor time its thread used, not by elapsed time,
  and prints both. The check keeps dozens of fresh copies runnable on four processors while it
  clones, so elapsed time also counts the turns those copies take and whatever the host steals. A
  slower clone still fails, since its own work is what is counted. Resume keeps its elapsed bar,
  because most of it is the device's time.
- **D-932** Amend D-905 to admit QEMU/KVM in the measurement image that `world-check --kvm` builds.
  TCG's time says nothing about a real processor. The machine, its isolation checks and the
  witness are the ones TCG runs, and ordinary and release images still refuse the platform.
- **D-906** Extend D-905's opt-in witness through `VMRESUME`: after the first `VMCALL` exit, check
  its guest RIP and instruction length, advance RIP, then require a second `VMCALL` exit from the
  same VMCS. Each entry installs a current host stack and return RIP. This remains a VMX mechanism
  check and does not qualify a Linux guest or replace the phase gates.
- **D-907** Keep EPT tables as charged `Table` tokens owned by a distinct EPT object, never as
  native CR3 links. VM entry transfers that object to an active owner, which releases its frames
  only after VMCS clear and single-context INVEPT succeed. An uncertain boundary retains frames
  that hardware may still name. Guest RAM remains a separate charged data token.
- **D-908** Make a virtual processor an execution attribute of a world thread. Its state owns the
  VMX regions and EPT before the thread starts, and the first opt-in caller runs pinned on one
  processor. Native world freeze and snapshot refuse a world with a virtual thread until guest
  registers, memory and devices have one coherent capture boundary. The threaded VMX witness is
  a one-shot mechanism check, not evidence of guest preemption or Linux box cloning.
- **D-909** Seal an executable guest frame before publishing its EPT leaf, so the writable direct
  map never aliases executable guest code. After VMCS clear and INVEPT, VMXOFF and restored
  interrupts, release the sealed frame and wait for its direct-map flush. A failure to clear or
  invalidate still retains any frame hardware might name.
- **D-910** Map guest pages through their owning frame type: sealed frames can be EPT read-execute,
  writable arena frames can be EPT read-write without execute. Check guest page alignment, range
  and duplicate leaves before publication. The first witness gives code and data separate pages;
  guest writes must be observed through the data owner after exit. Clear leaves before returning
  either frame to the arena.
- **D-911** Keep guest general registers in a virtual-processor image across VM exits. Each entry
  installs a current host stack and return RIP, saves host callee-saved registers, loads the guest
  image and restores the host registers after recording the exit image. Guest RSP stays in the VMCS
  and is synchronized at each entry and exit. The two-exit smoke checks changed registers and a
  post-resume guest write; XSTATE, interrupt delivery and guest preemption remain separate work.
- **D-912** Restore a one-page writable sealable object as a private read-only source when its
  mapping owns its sole strong reference and the object has no foreign mapper slots. A clone
  reserves its own frame before mapping; the first write copies and promotes that frame after the
  source translation is flushed. Mapping records name private pages by slot, so an executable
  initializer and mapping-only snapshot pages can coexist. Handles, aliases and incompatible
  colours keep eager copying. Recapture and archives record the page's current bytes.
- **D-913** Keep host and guest XSTATE in separate aligned images within one arena frame allocated
  after the virtual thread is pinned. Initialize the guest image, save and restore both images at
  every VM entry and exit, and restore the host image on VM-entry failure. Mask guest CR4.OSXSAVE
  and refuse a processor that requires it in guest CR4. The two-exit smoke changes the guest x87
  control word and checks its persistence and the host's original word. General Linux guest
  execution still requires interrupt handling and guest device state.
- **D-914** Keep guest EPT leaf ownership in one arena-backed page set rather than fields added to
  the stored virtual thread. Its sixteen typed slots own sealed executable or writable data frames
  at distinct page-aligned GPAs in the first 2 MiB; admission checks range, capacity, duplicate
  leaves and frame kind before publishing RX or RW/NX permissions. After VMCS clear and INVEPT,
  clear every leaf and release sealed frames through a merged direct-map flush. Uncertain cleanup
  retains the complete owner. The smoke writes a sparse data page before and after `VMRESUME`.
- **D-915** Serialize snapshot capture against every mapping and space ownership transition in
  its source world. A writer-pending world gate admits the capture only after existing readers
  leave and prevents new ones until capture ends. Process and staged space loans, commits,
  revocations and teardown carry a permit for their owning world; a capture carries the exclusive
  permit through its alias scan. A spawn holds the source permit before a descendant target permit.
  This closes the alias admission boundary needed before handle-bearing writable pages can share
  a snapshot source.
- **D-916** Change a guest-written EPT page to executable only across a quiescent VMX interval.
  Clear its writable leaf and invalidate that EPT context before clearing the VMCS and leaving
  VMX. Restore interrupts to seal the arena frame and wait for the host direct-map flush, then
  publish the read-execute leaf and relaunch the preserved guest state on the pinned processor.
  The page remains owned while revoked; any uncertain VMCS clear or EPT invalidation retains its
  owner. The generated-code witness checks a write, execute fault and resumed `VMCALL`.
- **D-917** Extend D-914's single owner to a sparse arena-backed EPT directory covering the first
  1 GiB of guest physical space. Each populated 2 MiB region owns one EPT page table and indexed
  slot pages for its guest frame tokens; directory chunks, regions and slots are allocated only as
  they are populated. Admission requires a data frame charged to the EPT's arena. After VMCS clear
  and INVEPT, retirement clears guest leaves and directory links before dropping every token and
  metadata page. An uncertain boundary retains the whole owner graph. The real-mode smoke checks
  allocation and retirement across two regions; it cannot qualify high-GPA guest accesses.
- **D-918** Extend D-912's deferred copy to locally mapped writable sealable objects with retained
  handles and aliases. The child prepays a complete private frame set and holds the sealed source
  until every child alias has left it. Under D-915's exclusive world mapping permit, promotion
  preflights all aliases, replaces each source leaf with a read-only child leaf and waits for the
  source flush before making writable aliases writable. Memory copy and seal promote through the
  same boundary. A refused preflight leaves source mappings intact; the owner releases source
  frames only after the last translation and reference have gone.
- **D-919** Keep host interrupts excluded while a VMCS is current. External-interrupt exiting and
  a clear acknowledge-on-exit control leave the APIC request pending. On such an exit, clear the
  VMCS and invalidate EPT before VMXOFF; restore host controls and selectors, then use the native
  interrupt wait so the IDT handler alone acknowledges the request and may schedule another thread.
  Relaunch the preserved guest images on the pinned processor. Bound the smoke's exit count and
  require a pending self-reschedule IPI to exit through this path. An NMI exit is terminal under
  the existing native NMI policy.
- **D-920** Extend the bounded VMX smoke to a separate IA-32e guest entry after the real-mode
  witness. Select the IA-32e VM-entry control only when the capability MSR permits it. Prepay and
  map five guest paging frames in the EPT owner, retain read-execute guest code and read-write
  non-executable data leaves, and use four-level guest paging to access a data page in the second
  2 MiB EPT region. Clear the prior VMCS launch state before programming checked long-mode control
  and segment state. The guest store, load, register and host frame readback qualify that path only
  on a VMX hardware run; the broader Linux boot remains a separate gate.
- **D-921** Enter Linux through the 64-bit boot protocol entry with all guest RAM identity-mapped
  by 2 MiB pages. The decompressor reads the BIOS data area and places its trampoline in low
  memory while it still runs on the loader's tables, before it installs its own. Tables that map
  only the boot pages and the kernel window gain nothing, because the guest owns all of its RAM.
- **D-922** The reference image's root is squashfs with every block stored uncompressed, written by
  `xtask`. The kernel and its modules come from Alpine's netboot release directory, which keeps every
  point release, while the package mirror drops a superseded `linux-virt` package. The modules
  published there include squashfs but neither erofs nor ext4. The format is read-only by
  construction, and stored blocks need no compressor in `xtask` and no inflation in the guest.
  `crun` and `jq` are the static binaries of their projects' tagged releases for the same reason.
- **D-923** A guest's virtual processor is a value its caller runs, not an attribute of a thread
  (replaces D-908). The box's monitor already has a thread that waits for the next exit, and a
  second thread would add a switch to every port access. Nothing of the guest stays on a processor
  between runs, so the caller may migrate and a freeze needs no cooperation from the guest.
- **D-924** The nested tables are the only record of a guest's frames, and guest pages are writable
  and executable inside the guest alone (replaces D-914, D-916 and D-917). An operating system
  writes and runs its own pages constantly, and the sealed-code path cost an exit and a machine-wide
  flush for each. The guest gains nothing by it, since no address space of the host maps its pages.
- **D-925** A clone links the image's nested tables instead of filling an empty space on demand.
  Reads of the image then take no exit, and a write costs one copy of the page and at most three
  tables. The image is a separate copy in the root arena, because frames cannot change arenas and
  the frozen box may be deleted before its clones.
- **D-926** The guest starts and stays in 64-bit mode with no local APIC, no extended state past
  SSE and no hardware random source. Linux needs none of them, each would add state to every
  freeze, and a random instruction would let copies diverge from what the box's stream gives them.
- **D-927** Exclude a second thread from a guest with a try-lock that answers `BUSY`, not a wait. A
  run can last until its deadline, so a waiter would sleep on another thread's guest without one of
  its own, and a monitor with one thread per guest never meets the refusal.
- **D-928** Derive a guest's counter from the world clock through the inverse of the calibrated
  conversion, and round a snapshot's elapsed time up to the clock precision. Saving the guest's own
  counter would give a world two clocks that part at each clone. Rounding down would let a raw
  counter in a clone read below the captured one; rounding up costs at most one precision step.
- **D-929** Give a clone its own read-only object over the snapshot's sealed frames instead of a
  weak name for the root's object. Handles, mappings and seals then follow the rules of any local
  object, and the counted source keeps the frames, as an inherited executable does.
- **D-930** Move the reconnect endpoint after every process of the clone is restored and before any
  thread is dispatched. Moving it first would need a way back out of a dying clone. The caller must
  hold every right the slot kept, because granting the slot's rights regardless would let a clone
  widen a weakened endpoint.

## Networking

- **D-974** The network protocol core is `libs/net-core`, written here, IPv4 only, with no unsafe
  code, no allocation and no dependency. An existing stack was the alternative. The only sound
  candidate carries a licence outside the closed list, draws initial sequence numbers from a shared
  generator that a peer can predict, lets any reset inside the window end a connection, and treats a
  sequence mistake as a panic, which would end the service for every tenant. The cost is a TCP with
  no field history, so nothing is claimed for it until it has run against another system with loss
  and reordering.
- **D-975** The core accepts untagged Ethernet, ARP for IPv4 and whole IPv4 datagrams, and answers
  anything else with a typed error. A fragment is counted and dropped. That departs from RFC 1122,
  because reassembly holds memory for a peer that has proved nothing.
- **D-976** TCP state holds positions and takes its storage on each call. A byte ring is a head, a
  length and a capacity, and out of order data is at most four ranges with the farthest dropped when
  full. Sequence numbers have named comparisons and a window test instead of ordering operators.
  Connection state stays plain data that moves with its world, a peer cannot grow it, and an order
  that is wrong across the wrap cannot be written as `<`.
- **D-977** An initial sequence number is a 4 microsecond clock plus SipHash-2-4 of both addresses
  and ports under a 128-bit key given to the generator. A peer that sees its own numbers learns
  nothing about another connection's. The hash is written in the crate because it is short and built
  for short inputs.
- **D-983** A receive and transmit pair of a network card is named by a weak handle that holds the
  card, the pair's number and the loan generation. It replaces the card, shard and generation
  numbers a driver passed before, so a program can use only a pair it was handed, and the right for
  each side is checked. The handle never carries `DUPLICATE` and a pair opens once in a generation,
  so a pair has one name. It keeps no loan alive. Block and NVMe queues keep their numbers until
  something needs to hand one on.
- **D-984** A network loan stays with one world and one process, whatever number of pairs it holds.
  One DMA domain covers the whole card, so pairs of one card given to two worlds would let each
  reach the other's buffers. Tenants share a card through the stack service instead.
- **D-986** The interrupt of a network card wakes a ring only when an operation waits for it:
  `NetworkInterrupt` leaves its ring in one slot per pair and the handler takes it once. A driver
  can then wait for its card, its channels, its event and a timer in one place, and the handler's
  work stays constant.
- **D-991** A TCP connection is a value of integers with no clock, buffer or queue of its own. One
  function, `next_action`, decides both what `transmit` does now and when `next_deadline` falls due,
  so a connection cannot want something at a time its service was not told about. The alternative, a
  timer per purpose set by each path, is where such stalls come from.
- **D-992** A closed window is probed with an empty segment numbered one before the first
  unacknowledged byte. Every peer must answer that with its window, and it carries no data that
  would need its own retransmission. A connection is not given up while its peer answers, and it is
  given up only after its time has passed and three expiries went unanswered, so a service that
  stalled does not end connections that it never retried.
- **D-993** TIME-WAIT is 60 seconds, the receive window stays below 1 MiB and there are no
  timestamps, so an old duplicate is refused by falling outside the window. The peer's segment size
  is held between 88 and 1460 bytes, because a smaller one would let a peer make each byte cost a
  frame.
- **D-994** Every answer to an unacceptable empty segment, an unexpected SYN or an inexact reset is
  limited to ten in five seconds, with SYNs, window probes and other strays counted apart. Without a
  limit, two connections whose numbers one forged pair of segments moved apart answer each other for
  ever. With one shared count, anyone who knows the addresses could use up the answers that a real
  peer needs.
- **D-999** A tenant's network state is one `Stack` value with its own address, key, tables and
  counters, and its buffers are one array the caller passes to each call. One stack whose tables
  carry a tenant field was the alternative; there a single missed check would show one tenant to
  another.
- **D-1000** A connection whose program has closed it is reset after 180 seconds, or 240 in
  TIME-WAIT, and one in FIN-WAIT-2 or TIME-WAIT gives way when the table is full. The RFC sets no
  such limit, but a peer that answers every probe could otherwise hold a slot for ever.
- **D-1001** Closing a connection with unread bytes, or receiving bytes after the close, resets it,
  because the peer must not take those bytes for delivered.
- **D-1002** A SYN takes a half-open record and never a connection, and the oldest record goes when
  128 are held. A handshake is therefore lost when 128 others begin within its round trip. SYN
  cookies would hold nothing, but they lose the peer's options, so they are left out until a flood
  is measured.
- **D-1003** An answer goes to the hardware address its frame came from, and an address learned from
  a request is confirmed on its first use. A forged source then costs no lookup, and a forged
  request lasts only until the owner answers.
- **D-1004** Each answer limit draws its own budget for each second, because with one shared draw a
  peer could read one limit by using up the other and so find which ports are bound. A datagram
  whose neighbour is silent holds back no other, and at most 16 addresses are asked for at once, so
  forged peers cannot push out the real ones.
- **D-1012** A shared ring has a sleeping word for each side, and each header line is written by one
  side only. A program blocked on a full ring can then sleep as well as one blocked on an empty one,
  and its peer raises it once. The geometry is compiled into both sides and never read from memory.
- **D-1013** Shared memory is reached by aligned 32-bit loads and stores and bulk copies in
  assembly, in an address window of its own from 2 to 3 GiB. A race with a hostile peer is then not
  a data race in the language, and no image, first stack or kernel placement lies there.
- **D-1014** A frame lost to a full ring is counted in that ring's header by its producer, so the
  stack reads the count without a message or a kernel call. A frame for no tenant is dropped
  uncounted, because it belongs to nobody.
- **D-1015** The streaming VirtIO queue gives each network buffer its own state and takes buffers
  back in any order, so one slow frame no longer holds a batch. It ignores the used length of a
  transmit, drops a runt receive, and ends on a receive that is longer than its buffer or shorter
  than its header.
- **D-1016** Refines D-940. The box driver and the network driver share one adapter for each card,
  one start and one handover, and the entry thread ends after the handover. A thread left in
  `EventWait` would wake on every raise.
- **D-1017** The network driver sleeps in one `RingWait` with a `NetworkInterrupt` and an
  `EventRead` both pending, and each names the last count its own completion returned. A count taken
  from the doorbell call could hide an arrival. The cost is one empty pass at the start.
- **D-1018** With no room on the card the driver waits for the card alone and leaves the stack's
  ring as it is, because a stack with frames queued cannot help and its raises would be wasted.
- **D-1019** A bad index, length or message kind ends the side that finds it. The supervisor then
  retires both worlds, names on the console which side ended and takes its exit status. It does not
  restart them, because no caller needs that yet.
- **D-1020** The supervisor sends one tenant table in one format to the driver and the stack, and
  their greeting makes them agree on the version and the tenant count. Eight tenants is the limit,
  which fixes the message size.
- **D-1021** The image builder checks the form of all three witness binaries on every build, so a
  program with no run command yet cannot rot.
- **D-1036** A tenant's world may hold a session with the network stack: one channel, one object
  that the stack's world owns, and each side's event. It still reaches no other world and no
  manager. The supervisor fixes the tenant when it opens the session and no message names one, so a
  session adds no reach beyond the tenant's own network. Amends D-745.
- **D-1037** A session's memory belongs to the stack's world and has one mapper, so a program's
  death cannot take a page the stack uses. The price is that a program faults if the stack ends its
  session.
- **D-1038** A listener is a channel whose program end can be read, closed and moved but not
  written. Each accepted connection is one claim on it, with an index, a generation and a random
  word. Moving the endpoint moves the queued claims, so no table of owners is needed. Every wrong
  claim draws one answer, so guessing teaches nothing.
- **D-1039** The end of a stream travels in the stream's own ring, because a request beside it could
  pass the bytes before it. An area is used again only after the stack has answered its close.
- **D-1040** A connection whose program ends is reset, because a FIN would tell the peer that a cut
  stream was whole. A claim nobody adopts is reset after 10 seconds, because it holds a place in the
  tenant's table.
- **D-1041** The stack never waits on a channel. It reads them after a raise and otherwise at most
  every 10 ms while busy, so a program that never answers holds one session place and nothing else.
- **D-1042** The stack's memory is made and mapped at start by the ring 3 runtime, which closes the
  only handle to it. Statics would have cost every process of the image the same memory.
- **D-1068** `echo-check` tests the network service against the host's own TCP stack through QEMU's
  user network, on both cards. A peer written here would share our reading of TCP, and a TAP device
  would need privileges. QEMU picks the forwarded host ports and the check reads them back over QMP,
  so checks that run at once cannot take each other's port. The user network ends each connection at
  QEMU and starts another to the guest, so the check shows the guest against QEMU's TCP and does not
  measure the network.
- **D-1069** `echo-check` retries refused connections only until each tenant has echoed one byte.
  The service says nothing on serial when it listens, and a line for the check alone would be an
  interface nobody else reads. Any later refusal is a failure.
- **D-1074** The stack service shares by credit in bytes. In each pass a tenant has one turn at its
  arrivals, one for each session and one at the ring to the card. A turn adds 32 KiB, a frame or
  message takes its length but at least 256 bytes and a request 4096, debt carries over and unused
  credit is lost. One rule then bounds the card and the service's thread, and a tenant's share does
  not depend on how much it asks for. The floor is there because a short frame takes a ring place
  and a copy like a long one.
- **D-1075** A tenant has no weight and no budget beside its fixed tables. Every table and buffer is
  already per tenant, so a full one refuses its own tenant only, and a weight nobody sets is one
  more value to check.
- **D-1076** A listener is handed on by moving its endpoint between two programs of one tenant, and
  the stack takes no part. Unread claims move with it, a claim that meets a moving or full endpoint
  is offered again every 10 ms until its connection is 10 seconds old, and the giver lives until the
  taker answers. Amends the rule that a claim the endpoint did not take reset its connection.
- **D-1077** A tenant is dead when its last program has ended, and only the supervisor says so. The
  stack then resets every connection, those already closed by their program included, sends the
  resets in the tenant's normal turns and drops it. Its memory stays with the stack's world, which
  holds a fixed amount for each tenant, and nothing is started again.
- **D-1081** The network service ends when its last program has ended. The supervisor retires the
  programs' worlds first, then the driver's, then the stack's, because a live driver faults on the
  memory of a dead stack.
- **D-1082** The network supervisor reports counts as the exit statuses of programs that do nothing
  else. The kernel records them, so the host reads no console text and the kernel gains no
  operation.
- **D-1083** The echo check has a hostile tenant without a filter. Its programs look for a marker
  that only other tenants are sent, and for bait of their own that proves the search works. Each
  session ends by a breach the host names. The stack counts frames that bear another tenant's
  hardware address, and that count must stay zero.
- **D-1084** Beside a flood the first tenant's traffic may take 8 times as long as alone. This shows
  that a flood does not starve another tenant, and not how the two share. The service lets one
  tenant use what another leaves idle, so a tight bound would fail a correct one. The other counts
  are printed and held to no target.
- **D-1085** Amends D-1069: `echo-check` also retries refused connections to the two ports of the
  hostile tenant, each until its program has sent one byte. Those programs start after the echo
  servers and say nothing on serial either. Any later refusal is a failure, as for the echoing
  tenants.
- **D-1086** An expired neighbour address still serves while it is asked for again, for at most
  three seconds. Without it, everything to that neighbour would wait for an answer once a minute,
  and a reset sent then would be lost.
- **D-1098** A listener's accept queue holds 32 connections, half of the connection table, and a SYN
  that finds no place in the queue or the table gets no answer. The peer sends it again. An answer
  would promise a place there may not be, and some peers lose bytes when a handshake is answered
  twice.
- **D-1099** The ACK of a segment that ends exactly at the next expected number is used, although
  the segment itself has been received before. BSD stacks repeat their FIN on every ACK until it is
  acknowledged, and without this each such ACK was dropped and the data sent again a second later.
  Older segments that carry bytes or a FIN still count for nothing. A forger gains no reach, because
  the ACK of an empty segment anywhere in the window is used already.
- **D-1100** Amends D-1068. In `echo-check` each guest port has one host port. QEMU shows the guest
  the client's port behind one address, so with several host ports two open connections could look
  like one, and a new SYN then ended an old connection. QEMU listens with a backlog of one, so the
  check connects again only once Linux shows that the last connection has been taken. That makes a
  Linux host a requirement.
- **D-1101** A tenant's ring of arrivals has 256 slots, the ring to the card keeps 128. Four
  connections with 32 KiB windows can have 184 frames on their way to a tenant, data and
  acknowledgments together, and beside a flood the stack left up to 183 unread. With 128 slots the
  driver dropped the rest. QEMU's TCP leaves recovery at the first answer that covers part of a
  window, so two losses in one window cost it its retransmission timer, a second or more. More
  connections can still fill the ring, and then the drop is TCP's sign to slow down. A smaller
  window would have cost every connection its rate, and a ring for every window a tenant can offer 2
  MiB and more.

## Extensions

- **D-978** An extension is written in the typed form that `libs/extension-form` defines and checks,
  never as machine code. Control is structured, every loop has a constant count of 1 to 256, and
  there is no jump, call, store or clock, so one forward pass bounds the running time and the kernel
  needs no search over paths. The hook's verdict is a linear obligation: every path gives it once,
  nothing follows it in its block, and a repeat body may not always give it.
- **D-979** The cost of an instruction is fixed in the form as the most machine instructions its
  emitted code may execute, and the emitter must keep to it. The declared cost must cover the
  inferred one and stay within the hook's limit, 256 for `RIGHTS` and 4096 for `INGRESS`, so a
  program's time is known before any code exists.
- **D-980** Each program has one encoding, and `if` and `repeat` close with different instructions,
  so the meaning and cost of an instruction never depend on its neighbours. A read outside the frame
  and a verdict outside the hook's set both give the hook's closed verdict, because a filter that
  fails must refuse.
- **D-995** The machine code of an extension keeps the form's registers in `r8` to `r15` and each
  repeat's counter in a stack word of its nesting depth. No instruction of the form can name a
  counter, the context, the frame or its length, so a program cannot change its own bounds. Both
  exits come before the body, so only the ends of blocks are patched, each once.
- **D-996** The emitter counts the machine instructions it writes for each instruction of the form
  and refuses the program when a count exceeds the cost in the form. A mistake in the table or the
  emitter then refuses a program and never lets one run longer than its type says.
- **D-997** A frame load compares the start and the end of the read with the frame's length and
  masks the offset with the carry of each comparison. It never subtracts from the length, because a
  wrapped difference after a mispredicted branch would give a mask that admits any offset. A frame
  shorter than the read can still be read for up to 8 bytes at its start past a mispredicted branch,
  so the caller supplies a pointer where that is harmless.
- **D-998** The emitter hides every 32-bit value of a program behind a random word given for that
  load, and writes a trap after each exit and return, after the last instruction and in the rest of
  the array. Without these an author could place chosen bytes at a known distance in ring 0 code, or
  an older program's tail could follow a new one, and a processor that is steered or runs on
  speculatively could decode them. It costs one instruction for each value, so the form charges one
  more for a constant and a load and two for the high half.
- **D-1049** Ring 0 runs a supplied program only through a chain of typed values, each made from the
  one before: a checked program, a draft of emitted code, sealed code and mapped code. No caller can
  map a byte the emitter did not write, and every other mapping call still refuses an executable
  page.
- **D-1050** Extension code lives in a fixed window in the top-level slot of the device window.
  Activation reserves it, so no root changes later. The roots ring 3 runs on do not map it, and
  every general map and unmap call refuses it.
- **D-1051** Each arena node has 8 places for code, each of 16 pages: up to 8 of code, then at least
  8 unmapped. A place is found from its arena's index, so no world can use up another's, and the
  ninth live extension of a world answers `LIMIT`.
- **D-1052** Extension code is not placed at random. The kernel image is linked at a fixed address,
  so ring 0 addresses are known already. What its author must not know is the bytes, and a fresh
  random word for each load hides them. Before the generator is seeded a load answers `UNAVAILABLE`.
- **D-1053** Running an extension borrows its code, so no processor is inside when it ends. Its end
  clears the leaves, waits for the flush, gives up the place and then returns the frames. The place
  comes back only after the flush, since a stale translation could otherwise run reused memory.
- **D-1054** `ExtensionLoad` names a code quota with `MODIFY` and is charged the pages its code
  needs. A world without executable authority then cannot bring code into ring 0. The credit follows
  the code's end.
- **D-1055** An extension handle carries `TRANSFER` and `WRITE` and cannot be duplicated, so one
  handle and the worlds it is attached to are all that keep the code.
- **D-1056** A handle table takes rights only as a `policy::Allowed`, which is made by asking the
  world's rights policy, or by stating that the object is new or that its receiving world was
  already asked. A list of call sites would miss the next one added. Code that adds a handle cannot
  compile without one of the three.
- **D-1057** A handle that moves between worlds needs the policies of both. The sender's is asked
  when the handle leaves its table and the receiver's before it enters an inbox or a reply, so a
  refusal reaches the sender with every handle restored. Asking only at the read would leave a
  message no reader could take. A re-home asks the new world, and what it refuses arrives dead.
- **D-1058** The right to answer a call is asked before the call commits and again when the read
  installs it. The second asking covers a call that a re-home carried into another world. A refusal
  there drops the right, so the caller gets `ABANDONED`.
- **D-1059** `ExtensionAttach` takes a descendant of the caller's that never began a spawn, once. A
  policy that could arrive or change later would leave handles it never judged, and every read of it
  would need a lock. It answers `BUSY` while another operation holds the world's record, since the
  write needs the record alone.
- **D-1060** A new world shares its parent's policy, and a second one cannot be added below it. One
  world runs one program, so a derivation has a fixed cost. A narrower policy for a grandchild must
  be part of the program its ancestor attaches.
- **D-1061** A policy's code stays in the loader's world and on the quota named there. Each world
  with the policy holds a counted reference, so the loader may close its handle. A world closes only
  after its descendants leave, so the code outlives its users.
- **D-1062** A snapshot refuses a world with a policy. A clone is a child of the root, which has
  none, so it would escape. Carrying the policy into clones would need the extension inside the
  stored image, and nothing needs that yet.
- **D-1063** Creating a new object asks nothing. The policy decides which rights pass on, and world
  limits and quotas decide what may be made. The creator holds full rights to its new object, and
  every copy, move or seal of it is asked.
- **D-1064** A world has one extension load at a time and another answers `BUSY`. A draft takes 32
  KiB of kernel heap that no world pays for, and a flag for each world bounds that without letting
  one world delay another.
- **D-1070** `WorldCreate` takes a number of code pages and the caller's own code quota, moves the
  pages from that quota to the child for the child's life, and returns a handle to the child's
  quota. The pages are the child's whole limit, and a world created without them can seal nothing
  for execution. A child that makes code needs authority for it, and lending the parent's quota
  would let the child spend all of it. Amends the rule that only the root world has a code quota
  handle.
- **D-1071** A program seals for execution only against the quota of its own world. A grant returns
  to the parent when the child ends, so pages that another world had charged to it would outlive
  their charge. Amends the seal rule, which accepted any quota handle with `MODIFY`.
- **D-1072** `ExtensionLoad` needs `WRITE` on the code quota beside `MODIFY`, and only the root's
  quota handle is made with it. Without the second right, a grant of pages for code in ring 3 would
  also let the child bring code into ring 0. Amends D-1054.
- **D-1073** A tenant's packet filter runs inside the network driver's process, on the driver's
  private copy of a frame, between the choice of the tenant and the copy into its ring. The driver
  checks and emits the program itself and gets code pages for exactly the filters in the
  supervisor's table. The driver already sees every frame, so the filter adds no reach, and a
  refused frame costs neither a wake nor a copy. A refused program stops only its own tenant. Ring 3
  enters such a page only through `IngressFilter` in `witness/rt`, which reads the sealed page back
  before it is ever called.
- **D-1078** An extension may be written in a subset of eBPF, which `libs/ebpf-form` translates into
  the typed form. Nothing trusts the translator. Its output passes the checker like any program, so
  an error in it can give a wrong verdict and no unsafe code. The alternative was to verify eBPF and
  run it directly, which would put a search over paths and a second instruction set where one
  forward pass now suffices.
- **D-1079** A packet filter in eBPF reads the frame with the legacy loads `LD_ABS` and `LD_IND`,
  and not with the packet pointers of XDP. These loads read network order and end the program with 0
  outside the frame, which is what the form's `load` does. Packet pointers would need a proof of
  each bound along each path. The instruction set calls the loads deprecated, which is the price. A
  filter passes a frame when the low 32 bits of its answer are not zero, as a socket filter does.
- **D-1080** Code that both sides of a branch share is translated once for each side. The form has
  no jumps, so sharing would need flags kept across blocks and values joined from two paths. A copy
  has one path, so what each register holds there is known exactly. The form's 448 instructions and
  8 blocks and the translator's 1792 steps bound the copying, and a program with too many joins is
  refused.

## Operability

- **D-987** The crash log is 16 KiB of ordinary RAM: the most aligned address in the middle half of
  the largest usable run below 4 GiB. Every boot of one image on one machine computes the same
  address, away from both ends of the run, where firmware and the bootloader allocate. It is the one
  usable run that `mm::init` does not zero (amends D-497), and it is outside the frame allocator, so
  the exception reaches no other memory. A UEFI variable was the alternative. It would survive power
  loss, but it needs firmware calls in the panic path.
- **D-988** A stored panic is one line of printable ASCII under a SHA-256 digest that is written
  last, and the lines of the region are flushed because a platform reset discards the caches. The
  reader treats the region as hostile bytes. The reporter writes the panic to serial first, then
  stores it, then writes the completion record, so a fault while storing loses only the store and
  the completion record says that the store has ended (amends D-260).
- **D-989** A boot reads the crash log, clears it, and only then lets its own panics be stored. The
  recovered text goes to the log, to a `recovered-panic` boot record and to the first program as a
  sealed read-only object, which the bootstrap names with role 10. A panic before the log was read
  leaves the older record in place, so the report says an earlier boot rather than the last one.
- **D-990** `cargo xtask crash-log-check` is outside the gate. It boots a kernel whose `crash-probe`
  feature panics on purpose, resets the machine with its memory kept, and requires the next boot and
  its ring 3 program to report the same text. No released image can carry the feature.
- **D-1023** `WorldMetrics` is an operation beside `WorldInspect` and reports only what that does
  not: `WorldInspect` keeps frames, CPU service and sectors. Growing `WorldInspect` was refused,
  because it answers in the two words of one completion and its flag form is for the root alone.
- **D-1024** Counts live in one cache line per processor and arena node, in 2 MiB of zeroed kernel
  memory. Counters per thread would need a hold of the thread's record at every entry and a fold
  when a thread ends, during which a walk over the threads can miss or repeat it. A counter in the
  world's record would be one shared line on every gate call.
- **D-1025** Applies D-823 to world metrics. A count that other worlds can raise goes to the root
  alone, and the rest to any holder of `INSPECT`. Interrupts are the only such count, and a flag
  says whether it is present, so a withheld one never reads as zero.
- **D-1043** Every processor keeps its last 1024 events in its own 32 KiB ring, always on, and a
  full ring overwrites its oldest. The one writer runs with interrupts off and publishes a begun
  count before it touches a slot and an ended count after. A reader takes the ended count, copies
  and reads the begun count again. A stall is explained only by what was recorded before anyone
  asked, and a writer that waited or locked could cause the stall it should show. So a slow reader
  loses records and is told how many.
- **D-1044** The trace records switches, gate calls, ring 3 faults, interrupts, the starts and ends
  of worlds and processes, and flushes that wait past 2^20 counter ticks. Shootdowns, stop requests
  and ring 0 faults are not recorded: the first would fill the rings, and the panic report covers
  the other two. Names leave out generations so that a record stays four words.
- **D-1045** One object names the trace. Only the bootstrap message hands it out, and it cannot
  enter a world other than the root, because it shows raw host time and what every world does. The
  console's bootstrap handle gains `DUPLICATE`, so the exporter and the terminal can both print.
- **D-1046** The crash region is split in half: the panic, then the newest 8 trace records of each
  processor under the same sequence number, stored only once the panic is complete. What came before
  a panic often explains it, but it must never cost the panic itself. The panic now has half the
  region, and the object that ring 3 gets carries the trace lines too. Amends D-987, D-988 and
  D-989.
- **D-1047** A flush that waits past 2^20 counter ticks is reported once, while it still waits,
  through a fourth function in `Handlers`. One that never completes would otherwise leave nothing,
  and `wost` cannot name the kernel's trace.
- **D-1048** The trace exporter is an ordinary process of the root world that runs 3 rounds and
  prints counts and the newest few records. Printing every record would fill the trace again, and
  the console is shared with the terminal.
- **D-1102** Amends D-1043 and D-1047. `wost` passes the number of a gate call to a fifth function
  in `Handlers` before it sets the interrupt flag, and the kernel records the call there. Interrupts
  and switches are recorded with interrupts off too, so none of the three turns them off a second
  time. The exclusion and its ledger were most of a record. On hosted machines the trace had cost
  the cheapest call, 550 to 1200 ns long, another 29 to 50 ns, and now costs it 11 to 24. Recording
  only some calls would have cost less still, but a stall is explained only by a trace that misses
  nothing.

## Replay

- **D-1005** The log of a recorded world lives in a sealable memory object of the root, pinned by a
  reference and a writer. A shareable object could be mapped by another world, and the log holds the
  world key.
- **D-1006** A log is one handle with `WRITE` alone, and closing it ends the recorded world. No
  world may run on unlogged, and one fixed reader needs no lock to find.
- **D-1007** Time page version 3 adds a recorded mode, in which the page moves only inside a kernel
  entry. A program that spins on the page would otherwise wait for ever and could not tell why. The
  refresh alarm stays armed for such a world, because it is what brings the spinning thread of a
  killed one back into the kernel.
- **D-1008** A recorded call reserves room for the most it can be told before it next waits, and
  hands over what it wrote before every wait. Reserving once for a whole call would let repeated
  wakes fill the log with bytes the reader may not free.
- **D-1009** The log holds every message a recorded world reads and does not mark the ones its own
  channels carried. Replay executes those and compares, and the only endpoint with an outside peer
  is the one `WorldRecord` moved in.
- **D-1010** A call or operation outside the list of a recorded world answers `DENIED` and leaves no
  record, because the answer never varies. A message that names handles is refused at its sender in
  both directions; one queued before the start answers `DENIED` to its reader and stays at the head.
- **D-1011** `ReplyReceive` logs the status of its reply on its own. The world learns only that a
  reply was refused, but whether the reply right is spent depends on the caller outside, and a
  replay that guesses would give out different handles from then on.
- **D-1026** A replay starts only from the snapshot object its log names. Each image draws a random
  16-byte identity when it is captured or loaded, and `Start` carries it, so a log replays only
  while the machine that recorded it still holds that snapshot. A digest of the image could replace
  the identity later and let a stored image serve. Amends the `Start` record.
- **D-1027** A replay takes the world key of the recording it repeats, the one exception to every
  copied world drawing a new key. Handle values depend on the key, and a program may keep, compare
  and send them. It is safe because a replay holds no live endpoint, device or shared memory, which
  the code checks.
- **D-1028** The outside peer of a replay is an endpoint with no peer, already closed, in the
  reconnect slot the recording used. It is the one endpoint the log answers for.
- **D-1029** `LogAdvance` serves both directions and each position keeps its owner: the kernel moves
  what it has read, the root moves what it has handed over. A second operation would have repeated
  the first.
- **D-1030** A replay waits for log bytes only at the start of a turn or before it ends, until the
  next `Time`, `Return` or `End` is there. A live follower therefore lags by one turn.
- **D-1031** The log says which submissions waited, with `Pending`, and which pending slot each
  completion came from, in the last word of the completion, which is zero everywhere but in the log.
- **D-1032** Refusals the world did not decide (`NO_MEMORY`, `BUSY` and the nesting `LIMIT`) are
  repeated from the log and not executed, since the machine around a replay differs from the one
  that recorded.
- **D-1033** A log that ends in a kill may end anywhere. A replay that meets that `End` is killed
  too, and no fault is reported for it.
- **D-1034** A dying recorded world logs only its `End`, because the answers a kill produces could
  not be reproduced.
- **D-1035** A recorded world cannot make a staged space. The reaper clears a closed one, and when
  it does so decides whether a later seal answers `BUSY`, which a replay that does not sleep could
  not repeat. Such a world cannot spawn, so it loses nothing.
- **D-1065** `WorldDigest` returns the SHA-256 of a resident snapshot's save stream without its
  accessed bits, to a root holder of `INSPECT`. It reuses the stream because that already has one
  form for all a snapshot holds, so equal digests mean equal state, and a field added to an image
  enters the digest with it. Accessed bits are left out because the processor and the reclaimer
  change them without the program. A guest is refused, since the stream has no form for one.
- **D-1066** A log holds no digest, and record kind 7 stays unused. A digest needs a parked world
  and a capture that the root asks for, so a replay has no point in its stream where it could check
  one alone. The root compares the digests of two captures taken at the same `Checkpoint`.
- **D-1067** `cargo xtask replay-check` is outside the gate. It boots the shipped kernel once with
  `bedrock-replay`, replays one recorded run and one recorded failure 100 times each, and requires
  equal digests and endings. It then changes one byte in a completion value, a return value and a
  sequence number, and requires the divergence at that record for that reason. A replay does not
  compare the bytes a log supplies, so one with a drawn byte changed must instead reach the
  checkpoint with a digest of its own, without which a digest that covers nothing would pass.
- **D-1087** A recorded world hands over every record it wrote before a message, call, reply or
  close takes effect outside it, before it gives up a call at its deadline or in a kill, and before
  it may sleep. A dying recorded world sends nothing. A root that holds the log up to an output it
  sees therefore holds every input that led to it. What a read shows outside, room in a queue or a
  call taken, is not held back, since holding it would wake the root for every read.
- **D-1088** `LogTakeOver` makes the handed log final and completes with its end. The replay's own
  thread goes on live at its first need of a record the log does not have, and writes the same log
  from the next sequence number. A switch the root made at a moment of its choosing would have had
  to stop the thread where the log ends, which only the thread can see. A log that has ended takes
  no further record, taken over or not.
- **D-1089** The world's outside endpoint keeps its handle, its rights and its frame, and takes over
  the queue and the peer of the endpoint the root gives. Amends D-1028: the outside peer of a replay
  has no peer until a takeover gives it one. Reply rights from before the switch answer
  `PEER_CLOSED`, since their callers went with the lost world.
- **D-1090** A call the log leaves open is sent to the new peer with what is left of its deadline.
  One whose wait the log shows past its deadline is not sent again and answers `TIMED_OUT` with
  `DELIVERED`, because the lost peer may have seen it end and may have taken it.
- **D-1091** World time goes on from the last time the log served. Ring timers and the deadlines of
  synchronous calls are kept in world time, in every world, so what was left of them is left still.
- **D-1092** A replay that takes over keeps its recording's world key, now with a live endpoint and
  after the recording is gone. Amends D-1027, which allowed the shared key because a replay holds
  nothing live. The key scatters handles and addresses and names nothing in another world, and the
  random stream does not come from it.
- **D-1093** A refused `LogTakeOver` leaves the log, the world and the endpoint as they were, so the
  root can ask again. The one frame the step needs is lent by the caller's world, because a world
  that had used all of its own could otherwise never be taken over.
- **D-1094** `cargo xtask durable-check` is outside the gate. It boots the shipped kernel with
  `bedrock-durable`, kills a recorded TCP server in the middle of each stream and requires that its
  client sees no reset and no wrong byte. A replay of the joined log must then reach the digest of
  the world that took over. The image is its own because a kernel names one supervisor for each
  image.
- **D-1095** The commit rule belongs to the gateway in ring 3. It takes a frame, then reads the
  log's position, and releases the frame once the standby's log holds all up to there. Read in the
  other order, an input logged between the two could be missing. The kernel already hands over every
  input before an output (D-1087), so no mark travels with a frame.
- **D-1096** The gateway repairs nothing. A frame lost with the primary, dropped for lack of room or
  sent twice is TCP's to repair, so neither the world nor its client has a protocol for a takeover.
- **D-1097** In the check the loss falls at a drawn step and the log is not read after it. Rounds go
  on until it has fallen before the copy held the request, between that and the answer, between the
  answer and its release, and between two requests. Half the rounds wait for the request's record
  before they read a frame, since the second case is otherwise rare. The other half check that the
  kernel keeps the order.
- **D-1103** `libs/takeover` alone decides which machine may let a frame of a world out, acknowledge
  its log, claim and hold a term. The ring 3 program, the check on the host and the proofs use the
  same code, because a rule written twice can differ. It takes messages and log positions as
  arguments and has no clock and no input or output, so what makes a machine suspect another stays
  outside the rules that keep it safe.
- **D-1104** Two machines cannot tell a lost peer from a cut link, so an arbiter grants each term
  once, to the first that asks for the one after its newest. It answers every request with its
  newest grant and has no separate refusal, because a refusal that comes late could reach a machine
  that has won since. A request for term 0 only asks. The holder's sign of life carries the same
  grant, so a machine that was dropped learns it without the arbiter. There is one arbiter, and it
  forgets no grant while a machine that knew it runs. While it cannot be reached no term is gained,
  a healthy pair goes on, and nothing false is sent. A group of arbiters that agree among themselves
  was left out: it is a consensus protocol of its own and changes nothing in the rules here.
- **D-1105** A primary that pairs tells its standby the highest log position that anything let out
  so far depends on, and the standby claims only once it holds that much. Frames that left while the
  primary was alone waited for no acknowledgement, so without this floor a standby could take over
  with less than the client had seen. A standby that is granted a term counts all it held as let
  out, since the lost primary may have done so.
- **D-1106** A claim changes only what a machine asks the arbiter, and it is never withdrawn. Until
  the answer the primary goes on releasing and the standby goes on holding and acknowledging. A
  standby goes live only when it learns of its grant, and it then holds all it ever acknowledged, so
  to stop at the claim would protect nothing and would let a false suspicion stall a healthy pair
  while the arbiter cannot be reached.
- **D-1107** A primary pairs once in a term and leaves the pair only when it learns of a grant of a
  later term, its own or another machine's. A machine never joins a term it had a part in, and one
  that loses its copy draws a new identity. So an old acknowledgement never vouches for a newer and
  shorter copy, and an old grant is never taken twice. The price is a whole new copy after each lost
  claim.
- **D-1108** Log positions between machines count from the start of the world's one log, across
  snapshots and takeovers, and are ends of whole records, because a takeover accepts no part of a
  record and each kernel counts from the start its own replay began at.
- **D-1109** A recorded world that leaves a checkpoint where it was captured writes a later `Start`,
  which names the newest finished snapshot taken there, and leaves with the registers of a new
  thread. A snapshot has no registers, so this is the only state that both the world and a clone of
  that snapshot can have. None is written while the world holds an open endpoint other than its
  outside one, since no snapshot has that endpoint's queue. So one log goes on across any number of
  snapshots, and a follower may drop all of it before the newest one it holds. Amends D-1026 and the
  `Start` record.
- **D-1110** A replay passes a later `Start` only where a capture would be admitted. The record
  comes from the root, and without the check a forged one would let a thread enter ring 3 at a place
  and on a stack that nobody had looked at.
- **D-1111** `WorldExport` and `WorldImport` carry a resident snapshot as one stream in a memory
  object, whole or as what differs from a base, and keep the identity drawn at its capture. A log
  can then replay on a machine where its world never ran. A digest as identity was left out, because
  it would hash the whole image while the world stands still. The SHA-256 at the end of the stream
  finds damage and not forgery, so an identity names one image only among streams that a kernel
  exported. Amends D-1026, by which a log replayed only in the machine that still held the snapshot.
- **D-1112** An import names the caller's code quota, because a stream can carry executable pages
  and must bring in no more code than `MemorySeal` would with the same handle.
- **D-1113** A snapshot stream names the cache colours, the enabled extended-state components and
  the feature words of its processor, and an import that finds one different on its own is refused
  `UNAVAILABLE`. A frame grant is a mask of colours, and a program may have chosen its instructions
  by the features. Translating the mask would change the digest and still not move the program. The
  words that name the model are left out, so machines of like features qualify.
- **D-1114** `cargo xtask replay-check` also runs a program that goes on past two snapshots, one
  that calls out of its world while its log wraps and is handed over in parts, and one that parks
  where no capture is admitted. Exports and imports are compared by digest and by a replay from the
  import, and an increment must be at most a quarter of the whole. One machine makes and reads them
  all, so two unlike machines are covered only by altering the stream's header. Amends D-1067.
- **D-1115** `cargo xtask takeover-check` runs the machines, the arbiter and the client in one
  network and PID namespace, joined by a hub of its own that carries one frame at a time. Every
  frame then has one place in one order, and a claim about what was sent before what can be judged.
  A check that is killed leaves no machine behind, not even a stopped one.
- **D-1116** A takeover is judged by the frames, and a machine's reports only add to that. A machine
  that is wrong about its role would report the same mistake.
- **D-1117** The harness reads the link between the machines and holds a paired primary to what its
  standby had confirmed. That shows a primary that does not wait in normal operation, where a loss
  would have to fall in the right microseconds.
- **D-1118** A loss falls while the hub holds every frame, at a moment named by the exchange and not
  by a clock. It ends as the next term is granted, some time after the service answers again, or at
  a drawn time whatever has happened by then, because the old and the new primary meet only around
  the grant. A seed repeats the kinds, moments, ends and order of the losses. It does not repeat the
  timing or which kind of standby a machine becomes.
- **D-1119** No loss falls while a term is asked for and not yet granted. A term granted to a
  machine that dies before it learns of it has no successor, and the arbiter alone cannot mend that.
- **D-1120** An old holder may still send what was already acknowledged by the time its successor
  spoke. It has five seconds to fall silent, from when its loss has ended and the successor has
  spoken. Late answers harm nobody, and a machine that never stops is still caught.
- **D-1121** The check prints the delay and the client's longest wait from each loss until the pair
  is whole again, and holds neither to a target. The delay of a pair includes the hub's reading of
  the link and a second machine on the same host, and hosted machines differ too much for one limit.
- **D-1122** A machine of the pair reports by the exit status of a program and leaves the verdict to
  the host. The shipped kernel then needs no channel of its own for the check.
- **D-1123** Each loss explains exactly one new term, or none or one if it ended at a time of its
  own. The check compares the newest term with that before each loss and before the end, so a pair
  that splits when nothing was taken away fails.
- **D-1124** A standby's digest must also be a primary's. The one exception at each takeover is its
  newest digest, if the primary it followed was killed and had reported nothing after the last
  digest the two share. A digest that a live replay reached has a report of its own, since an
  imported snapshot shows nothing about the replay.
- **D-1125** A machine that holds a world keeps a base snapshot and every log byte since its
  `Start`, apart from the kernel's log. Takeover, joining and the final check all start from these
  two. A base is replaced only once the standby has answered with the same digest. A machine that
  finds its copy wrong serves nobody from it: it begins again with a new identity, or stops if it
  has already claimed, and the primary goes on alone.
- **D-1126** A checkpoint is asked for by an empty message. The holder stops giving the world
  frames, asks, and freezes when the world says it goes. After a takeover it probes instead, since
  the word may have been lost with the old holder, and it empties the channel before the world goes
  on.
- **D-1127** A joiner gets the current base and the kept log. No checkpoint is taken for it, and the
  pair forms only when it lacks at most 64 KiB, so no frame waits for a snapshot's transfer.
- **D-1128** The standby waits 2 seconds without a word and the primary 3. Signs of life go out
  every 200 ms, and the longest pause seen without a loss was about a quarter of a second. The
  standby is the shorter one so that it asks first when only the link is lost. A joiner has 30
  seconds, and the holder drops it as soon as the world or the kept log would have to wait for it.
- **D-1129** Snapshot work stays in the main loop, because only the process that made a snapshot can
  use it. The cost is a pause of about 10 ms to a quarter of a second for each MiB of log, depending
  on the host. Revisit if the kernel can digest in the background.
- **D-1130** A standby acknowledges before its replay gets the log. An acknowledgement says the log
  is held, not replayed, so the holder's frames need not wait for the replay.
- **D-1131** A holder with a live world announces the service's address each second and when a
  joiner connects, since a late frame or a lost announcement can point a switch at the wrong
  machine. One that claims does not, because it may already have lost the term.
- **D-1132** Each part of a snapshot names the digest its holder found, and a standby compares its
  own with it before it relies on the snapshot. The holder's comparison of the standby's answer
  stays, but a holder lost right after a wrong answer could not have kept that standby from taking
  over. Amends D-1125.

## Build, gate and release

- **D-881** Resolve the Bedrock workspace from the directory where `xtask` runs.
  A cached runner can be shared by several checkouts. Build inputs, vendored files,
  TAP peers and generated VMware machines belong to the checkout that invoked it.

- **D-875** Reserve a new directory for each TLC invocation of `model-check`, with separate
  transcripts and state directories for each configuration. Preserve progress and failures
  across retries. Run the liveness pass after exploring the complete graph to avoid repeated
  passes over partial graphs.

- **D-884** The Rehome state graph clears a record's world when the record goes away and clears
  a mover's copied link and cursor after their last observer. Retirement can clear an unnameable
  forward. World teardown keeps the dead record's forward because a mover can still read it back.
  The transition guards, checked bounds and fairness obligations stay the same.

- **D-845** QEMU runs reserve their scratch directories by exclusive creation. A process ID
  can recur across containers sharing one target directory. Only the successful creator
  removes its directory, so another live run keeps its image and recovery evidence.


- **D-790** Each generated VMware image carries a boot module with its generation ID. The kernel
  reports it once in the transcript. Qualification requires that ID in the transcript and rebuilds
  the image with the same ID before comparing digests. A transcript copied from a different
  generation cannot qualify the current image.

- **D-16** The build is self-contained: `xtask` writes the MBR, the FAT32 ESP and the VMware
  descriptors in Rust with no external imaging tool, uses the GNU host toolchain on Windows and runs
  whole on Linux (D-450), and a new system-level install needs the owner's approval.
- **D-17** Rust is pinned to an exact version in `rust-toolchain.toml`, because a floating channel
  lets a new lint turn the gate red without a commit, and nothing host-specific goes there (D-24).
  `limine` stays at 0.5.0 because 0.6 needs nightly, `fatfs` builds without `chrono`, whose Windows
  bindings need `dlltool.exe`, and the kernel links with `code-model=kernel` and static relocation.
- **D-18** QEMU (EDK2, with the machine type named exactly as `pc-q35-9.2`) is the development loop
  and a VMware Workstation boot is part of every phase's definition of done, so two firmware and
  device paths are exercised (D-218). A phase that adds a device adds it to the QEMU machine and the
  VMware template together (D-176).
- **D-25** Every vendored binary has a SHA-256 in a `CHECKSUMS` file that `cargo xtask
  verify-vendor` and the gate check, and an unlisted file is refused. Image assembly reads
  `BOOTX64.EFI` once, checks that buffer against its entry and writes that same buffer (D-379,
  D-380).
- **D-26** `cargo xtask ci` on the developer's machine is the gate. The hosted workflow,
  `.github/workflows/source-preview.yml`, runs a subset of its steps and boots nothing.
- **D-40** `xtask/src/elf.rs` reads the linked kernel after every build and requires every loadable
  segment in the higher half, page aligned and disjoint, the entry inside an executable segment, no
  writable executable segment, a `.bss` that costs no file bytes, and `.text` and `.requests`
  loaded, because a linker script that is incomplete still links.
- **D-482** `xtask` builds the witness in its own target directory, always in release, with
  `-C code-model=small` appended after the kernel target's `code-model=kernel`, where the last
  value wins, and without LTO, because fat LTO refuses to merge small-model code with the
  sysroot's kernel-model `core`. `xtask/src/image/witness.rs` checks the image against what the
  loader maps before packing it as the one Limine module.
- **D-220** Every locked crate has a reviewed license row in `supply-chain/inventory.txt`, and
  sources are crates.io only.
- **D-346** Controlled boots drive QEMU through QMP with bounded exchanges.
- **D-386** Every kernel build passes one exact rustflags list with `--remap-path-prefix` for the
  source root, the sysroot and the Cargo home, so shipped debug information names no host path;
  `cargo xtask debug` maps the source root back for GDB.
- **D-464** `xtask` trusts the checkout and the account that runs it: it reads and writes with the
  standard library and keeps no evidence bundle, committed SBOM or pinned debugger, because those
  defences guarded a developer's files against that developer. The gate's result on a commit is the
  record of a build.

## Tests

- **D-28** Checks that need a machine run in the kernel under the `selftest` feature, report through
  QEMU's `isa-debug-exit` port and are driven by `cargo xtask test-boot`, because a `no_std`,
  `no_main` binary cannot host `cargo test`; the feature never ships in an image.
- **D-65** The gate boots the self-test kernel in release and in debug, the debug boot being where
  an arithmetic overflow fails, and boots the shipped image, which must settle with no panic and log
  `user: ring 3 call observed`, the record the idle thread emits once after a call from CPL 3
  (D-427).
- **D-84** The ring protocol has TLA+ models under `models/`, including index publication with
  terminal ownership (D-229), run by `cargo xtask model-check` with a vendored TLC when a model
  changes, and `libs/ring-proto` uses proptest for its index arithmetic (D-112).
- **D-260** A kernel panic is written as one opening record with backslash, CR and LF escaped,
  followed by a completion record, the UART reports any byte it cannot send, and the host tool fails
  a boot at the opening record.
- **D-454** The suite's tiers are a boot smoke that must settle with its required records and no
  panic, syscall and ABI behaviour, isolation and security, a few edge tests per hostile-input
  parser, fixed-bug regressions, and a small tooling smoke set. Source rules are lints, attributes
  or types, never tests that read source text. A release is `cargo xtask ci` green, a VMware boot
  of both images read by `cargo xtask qualify-vmware`, and a person reading the release diff;
  `cargo mutants` and fuzzing are on-demand laptop work that never blocks a commit.
- **D-786** The release owner may publish once the exact commit passes CI, both fresh VMware
  boots pass qualification, and the uploaded artifact digests match. Automated release ownership
  is sufficient (amends D-454).
- **D-473** Proofs are Verus over the shipped `libs/` source, so the checked code is the built code.
  Exec functions carry `#[verus_spec]` attributes, a function with a loop sits whole in `verus! {}`
  because stable Rust refuses attributes on loops, and specifications and lemmas sit in one
  `verus! {}` module per crate. `vstd` is an exact-version, always-on dependency of proven crates
  only, since a feature gate would let the checked and the built code drift unseen; a plain build
  erases every ghost item. `cargo xtask verify` runs `cargo verus verify` outside the gate with
  `--no-cheating`, which refuses `assume`, `admit` and `external_body`, and
  `--no-external-by-default`, so no function is skipped for lacking an attribute; a crate's only
  exclusion is its `fmt` module. The Verus build is the one `tools/verus/VERSION` pins, made by
  `tools/verus/build.sh` from source at the pinned commits, because the published binaries need a
  newer glibc than the test host has. That host's g++ 12 has no `<format>` header, so Z3 is
  compiled with `tools/verus/format`, a stand-in that renders the `{}` fields of Z3's error
  messages; the Z3 tree itself is the pinned commit, unmodified.
- **D-510** A host test that a Verus proof states for every input is deleted, and a test stays
  only for what no proof states: `tlb-generation`'s enumerated catch-up test and `frame-space`'s
  free-count test went, while the search that finds a run straddling the hint keeps its test,
  because the proof shows a found run is free but not that every free run is found.
- **D-511** A proven type whose invariant ties several fields together changes them through one
  `no_unwind` function that borrows each field, with a lemma over the new values proven before the
  call, because Verus checks a type invariant after every field write and allows no temporary
  break. The same holds for a `FrameSpace` bitmap and its counters and a `Reservation`'s reserved
  and used counts.

## Conventions

- **D-19** The design lives in `docs/architecture.md`, written before or with the code. The wizard
  theme stays in product-facing strings, never in identifiers, and code comments never cite a
  decision.
- **D-463** Code carries no doc comments. `// SAFETY:`, `# Safety` and one line for a constraint
  the code cannot show are the only comments, because prose beside code restated it and drifted;
  the design lives in `docs/architecture.md`.
- **D-22** One `[workspace.lints]` table governs every crate, `xtask` included: `unsafe_code` is
  `deny`, lifted once at the root of `wost` and `forbid` in `libs/` and `xtask` (D-67). A
  suppression is `#[expect(lint, reason = "...")]`, with `#[allow]` only where `expect` cannot
  reach, and a lint is enabled in the commit that brings its count to zero (D-451).
- **D-27** The Rust API Guidelines are the house style, with the Rust for Linux coding guidelines
  taking precedence where they are more specific about kernel work.
