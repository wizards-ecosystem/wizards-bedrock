# Roadmap

This document orders Bedrock's work and fixes the design choices the order rests on. Bedrock is
Rust end to end (D-741) and owns everything needed to boot, run Linux in a world and be tested
(D-742). Each phase below ships with its own witness programs, written in Rust; they are checks,
not a userland. Every ABI change is versioned, so a witness never freezes an interface. Section 7
records what exists in the code today against this plan.

## 1. Position

The goal is to give an operator control of a whole running workload. Can the operator bound
its cost, recover it after failure and hand it to another machine while unrelated work keeps
running? Judge those operations by the state they preserve, the authority they expose and the
delay they impose on other worlds. The same questions apply to a native service and a Linux box.

Everything runs in a world, and a world is something the kernel can hold.
A world is a nesting group of processes together with everything it owns:
its memory and the kernel's records about it, its handles, its rings, its
clock and randomness, its budget and its child worlds. The kernel creates,
freezes, copies, moves, rewinds and destroys a world as one object, and
knows nothing about the files, programs or operating systems inside it.

Five rules hold from the first phase:

1. **A world owns everything it uses.** Every kernel byte a world causes
   lives in that world's arena, so a world is copied, moved or destroyed
   whole and accounted exactly.
2. **Everything that enters a world passes through the kernel.** Device
   data arrives as ring completions, and time and randomness are served by
   the kernel unless a world is granted raw access, so a world can be
   recorded, rewound and kept alive on another machine. A processor
   also shows ring 3 what it cannot trap, such as the output of its
   random-number instructions, and no log holds that
   (`docs/statements.md`, Clock, Limit).
3. **A world has only what it was handed.** No ambient authority: a world
   starts with nothing and reaches only the handles it was given.
4. **The walls are real and proven.** Isolation between worlds is the
   process boundary on a kernel small enough to prove.
5. **Fast by design.** Worlds reach devices and each other through
   per-core queues and shared memory, with no kernel entry on the steady
   data path where the processor allows.

Bedrock is the small, provably isolating base under servers. A tenant is a
world, made cheap enough that thousands fit on one machine. Bedrock runs on
x86_64 hardware. Linux and other software run inside worlds: Linux is
hosted, never imitated. Bedrock takes the place of the hypervisor under
Linux and also runs native worlds directly; hardware Bedrock does not drive
natively reaches that Linux by passthrough. The laptop is the owner's
showcase; nothing here claims a general-purpose consumer desktop.

Verified kernels with fine-grained locking, checkpoints of a whole system, failover by log
replay and clones in under a millisecond each exist in other systems. What Bedrock adds is all
of it on one kernel object, the world, with proofs of the rules that make it safe together:

| Part | What Bedrock adds | So far |
|---|---|---|
| One object | A world is frozen, cloned, recorded, replayed and taken over as one kernel object, under one set of rules for what enters and leaves it | Works, also between two machines |
| Copy | A world of four processes is cloned with its kernel records and drained rings in under a millisecond of processor time | Measured by `cargo xtask world-check` |
| Takeover | A world goes on when its machine is lost, at the exact point its log reached, as long as the arbiter can be reached. A reply waits only until the standby holds the inputs before it | Works between two machines that keep one server alive |
| Proof | Machine-checked proofs of the commit rule, the takeover, the fence and the derivation of handles, in the crates the kernel calls | Milestone 4 |
| Extensions | One small checker admits programs into the kernel, and its proof takes the place of a symbolic verifier. eBPF enters through the same form | The checker runs; its proof is in milestone 4 |
| Rights | A world's own policy program decides every derivation of a handle in it | Works; the logic around it is proven in milestone 4 |

## 2. Design choices fixed here

| Choice | Decision |
|---|---|
| Program loading | A user-space loader maps segments into a new address space and starts a thread. The kernel parses no executable format. Spawn takes a sealed, execute-bearing memory object (section 2, code loading) |
| IPC | The asynchronous ring (D-06) plus a synchronous call and reply path that switches directly from caller to server. Channels carry bytes and handles (D-110). A reply right is used once |
| Worlds | Processes live in kernel-enforced worlds that nest. Policy, limits and kill attach to a world. Each world keeps a flat set of its descendants rather than a tree, the layout that keeps the proof affordable |
| Kernel memory | Each world owns an arena of frames its parent donated at spawn or later. Every kernel object the world creates is carved from its arena by the kernel's own allocator; object sizes stay private; a dead world's arena is freed whole after the grace period. The kernel never allocates from a shared pool for a user request. Arenas are copy-on-write clonable from the first version |
| Cache colouring | The frame allocator knows each frame's cache colour from day one, kernel frames included. Policy decides per world: strangers sharing cores get disjoint colours; trusted or demanding worlds get huge pages and the whole cache |
| Clock and randomness | A world never reads the hardware clock unless granted. The kernel serves randomness too, but outside a guest a processor cannot trap its random-number instructions, so a world can still run them (`docs/statements.md`, Clock, Limit). Each world runs in a mode: normal (a fast kernel clock page at a precision the kernel sets, the default), recorded (served and logged, for replay and durability) or raw (a granted right; the world is then neither replayable nor timing protected). A copied world receives fresh randomness. Handle numbers and address layout come from a per-world seed |
| Multi-core | Application processors start right after the process and IPC basics, with fine-grained locking from the first bring-up. This replaces the earlier plan of a late multi-core phase that started from one big kernel lock |
| Drivers | Native drivers exist only where speed is the product: NVMe, the server NICs and the virtual devices of clouds and VMs. A native driver is safe Rust that reaches hardware only through tokens `wost` issues (D-13), sharded per core with one queue pair, one vector and one single-producer ring per core and no shared mutable state on the data path. It runs as a fenced process with its own address space, IOMMU domain and budget; small latency-sensitive drivers may run inside a budgeted kernel executor from the same source. Rings and buffers belong to the client, so a restarted driver is reconnected, not repaired. The intent log of submitted-but-incomplete operations is part of the ring contract, so storage restart is reset and resubmit. All other hardware is passed to a driver world: a Linux guest whose own drivers run the device behind the IOMMU and restart without touching the kernel |
| Network stack | A program on top of the kernel, never inside it. The kernel hands out device queues; a stack service holds the protocol core, which stays a platform-independent crate so a world can carry its own stack over its own queue with no interface change. A durable world does, so freezing it or taking it over keeps its connections. Programs see one socket interface whatever the home. Queues between driver, stack and program are batched shared memory, which is what sets the per-packet cost. There is no in-kernel network stack, and the driver order stays virtio-net, then e1000 |
| Kernel extensions | Programs in the typed intermediate form run in kernel hook points (driver ingress, ring filters, every rights derivation, world lifecycle, scheduling, tracepoints). The kernel holds only a type, effect and linearity checker for a small typed intermediate form and a tested emitter; no symbolic verifier and no compiler. Running time is bounded in the form's types. eBPF bytecode is accepted through a second front end that lifts into the same form and fails closed |
| Native ABI | The native ABI stays language neutral; Rust uses it through safe wrappers |
| World management | Only the world manager, a Rust program in the root world, creates, starts, stops, clones and kills worlds (D-743). On a server it acts only on orders from one control system fixed at install and proven by a key (D-744). A tenant's world reaches only its own network and holds no channel to the manager or another world (D-745). Screen and input are decided when the laptop comes up |
| Tenancy | A cheap world per tenant is the product; nesting lets a tenant spawn sub-tenants with fewer rights. Worlds of one owner may share a process as a research track (section 6) |
| Code loading | Write, seal, execute: seal consumes the handle and returns a new one, there is no unseal and no dual mapping, code generation is a transferable quota object, executable placement is randomized, and seal refuses while any live write reference exists |
| Storage | A content-addressed object store on raw NVMe comes first and holds world snapshots, disks and images. Storage reused from another world reads as zeros until its new owner writes it (D-748). WizFS (D-08) is built on it later |
| Linux | Linux runs as a guest inside a world. A box is booted once, frozen and cloned copy-on-write for each tenant, so a box costs only the memory it changes. Worlds of one owner may share a box; strangers never do. Each copy gets fresh randomness and its Linux is told to reseed, and copies for different owners share only the untouched frozen image (D-747). The reference image is a small Linux that runs standard container images (D-746). A bounded runner for static Linux binaries waits for evidence (section 8) |
| Proof | Each core piece carries a short written statement of what must be true. Proofs in Verus are written and checked at the milestones in section 3, against those statements. Between milestones a phase keeps one witness, a boot smoke check and a focused test for each real bug fixed |
| Architecture | x86_64 only. The `arch/` seams stay so this remains a choice. The capability format keeps spare fields for pointer-capability hardware and shared memory pools |
| Hardware | Real hardware waits until the mechanisms exist. QEMU is the loop and VMware the milestone (D-18) through every phase before the laptop phase |

## 3. Phase order

```text
  7  Processes, worlds and arenas          witness: init, supervisor, echo
  8  Multi-core                            witness: the same on 2 and 4 CPUs
     milestone 1: arenas, handles and memory maps; locking modelled
  9  Drivers as processes                  witness: virtio and NVMe fenced
 10  Storage write path and object store   witness: snapshot image round trip
 11  Worlds as values                      witness: clone 16, resume, diff
     milestone 2: drivers, the store, copy and freeze
 12  Linux boxes                           witness: a booted box cloned
     milestone 3: the guest boundary
 13  Networking                            witness: echo over the fenced NIC
 14  Extensions and the checker            witness: filter and rights policy
 15  Replay                                witness: record once, replay 100
 16  Durable worlds, on one machine        witness: kill mid-stream
     then across two machines              witness: power off mid-stream
     milestone 4: the checker, the commit rule, takeover, the fence,
     handle derivation, networking, replay, locking
 17  Schedulers and the runtime contract   witness: tail latency
 18  Operability                           witness: crash log read offline
 19  The laptop showcase                   witness: Linux on the HP ENVY
 20  WizFS                                 witness: crash injection, repair
     milestone 5: everything since milestone 4
Research tracks run beside 9 onward (section 6).
```

Each phase closes with its witness, a QEMU boot smoke check and a VMware
boot (D-18); a phase that adds concurrency adds its model (D-84). A
milestone closes when the proofs of everything built since the last one
check against their written statements, and what they find is fixed before
the next phase starts. A new check needs no mutation run (D-454).

Takeover across two machines and milestone 4 come before Phase 17.
Schedulers make a working base faster. The takeover and its proofs are what
the base is for, and they settle rules that a scheduler must then keep.

## 4. Mechanisms by phase

| Phase | Mechanism | Witness |
|---|---|---|
| 7 | Worlds with policy, limits and kill; flat descendant sets; per-world arenas, clonable and colour-aware; process object; spawn from a sealed memory object; exit status and child observation | A Rust supervisor spawns one child that exits 0 and one that faults, observes both, and a third that over-fills its arena is refused without touching its sibling |
| 7 | Channels with handle transfer; versioned bootstrap message; the call and reply path with single-use reply rights | An echo service answers through both paths; a handoff witness transfers every endpoint to a successor with no message lost or duplicated |
| 7 | Memory objects: map, unmap with a flush token, write-then-seal, execute right | Seal with a writable mapping, map executable without the right and mint the right without the capability are each refused |
| 7 | CSPRNG from `RDSEED`; the clock page and the trap on direct clock reads; per-world seeds; the log record format that replay and durability use; spare capability fields; directory enumeration; console and input device handles; user-space loader | The loader starts the supervisor from the image; `ls` over the ring; a direct clock read from a world without the right is refused |
| 8 | Application processors through Limine's request; per-processor stacks, tables, speculation controls and timer; per-processor run queues on `libs/eevdf`; TLB shootdown; PCID under paired roots (D-783) | TLA+ models of shootdown and the lost-wakeup re-check join `cargo xtask model-check`; no lock from Phase 7 is replaced by a global one |
| 9 | Driver tokens in `wost`; per-core shards; client-owned rings; one IOMMU domain per driver with static mappings; generation-tagged reconnect; the intent log | virtio-net and virtio-blk, then NVMe and e1000e, as fenced processes against the in-kernel executor on four processors: within ten percent at batch 32; kill the driver once a second under a write stream, recover in under 50 ms with no acknowledged write lost |
| 10 | NVMe write path; tmpfs mutation; the content-addressed object store with copy-on-write chunks; reused storage reads as zeros until written | An image written, deduplicated and read back by digest; FAT32 stays read-only |
| 11 | World snapshot to a handle; clone; freeze; resume; ring quiescence; kernel-reset clone identity and fresh randomness; a working-set record in each snapshot for prefetch on resume | A four-process world with open rings is snapshotted and cloned sixteen times concurrently; each clone under a millisecond, resume from the store under ten; a reused slot never reads its predecessor's pages |
| 12 | A guest as an object its world owns, whose one virtual processor runs in its monitor's thread (D-923) over nested page tables (D-924); virtio backends on Phase 9's fenced drivers; boot once and clone, with a reseed signal to each copy's Linux; the world manager starting and cloning boxes on the control system's keyed orders; the reference image; one trust group per box (D-938); device passthrough for driver worlds | An unmodified Linux guest boots on QEMU and VMware with virtio network and block; a booted box is cloned sixteen times and each clone runs without booting; clone time is recorded against a microVM snapshot restore on the same machine |
| 13 | NIC queues as capabilities; the stack service over the fenced e1000e with one socket interface; tenant fairness; MSI-X through remapping (D-372); user interrupts for completions where present, ring wake otherwise; vmxnet3 and cloud NICs behind named deployments | Echo through the stack service on QEMU and VMware; the handoff witness repeats with a listening socket; two hostile tenants share one NIC and neither reads the other's frames; kernel entries and copies per packet are counted and recorded |
| 14 | The typed intermediate form with bounded running time, its checker and emitter; hook points; eBPF front end | A packet filter and a rights policy in the typed form beside their eBPF twins; the checker's typing rules written for the milestone proof |
| 15 | Recorded mode; the completion log in a format that a standby can consume; served time and randomness on the log | Record once, replay a hundred times, equal state digests; a test that fails at random on a plain guest gives one answer on every replay |
| 16 | The world's snapshot and live input log go to a standby; a commit mark on every outgoing ring so a reply leaves only after the standby holds its inputs; on loss of the primary the standby takes over at the exact point the log reached; snapshots ship to the store in increments; a dead primary is fenced so it cannot return; warm standby by default, hot standby optional. Placement and rerouting belong to Bedrock's ring 3 base. Single-processor worlds first | Power off one host mid-stream: the world resumes on the other, the client sees no reset, state digests match and no acknowledged write is lost; the delay the commit mark adds to a reply is measured |
| 17 | Per-world schedulers under enforced budgets; a core grant that carries topology, with ring notices before cores are added or revoked; a per-thread shared page with extend, preempt-requested and blocked bits; timers through user interrupts with a ring wake fallback | A world scheduler beside the default on a tail-latency workload |
| 18 | Panic log to a reserved region; trace ring with a user-space exporter; per-world metrics; A/B boot; kernel-to-kernel boot | A crash log is read offline; an upgrade rolls back on a failed boot |
| 19 | ACPI through a user-space interpreter; driver worlds for USB, input, display, audio, Wi-Fi and Bluetooth over passthrough; hibernate | A stock Linux desktop boots in a world on the owner's HP ENVY x360 (i7-10510U), with touchpad, display, storage, audio and networking passed through to driver worlds |
| 20 | WizFS: copy-on-write B-tree, checksums, snapshots, on the object store | Crash injection and a repair tool (D-08) |

## 5. Hardware the design assumes

FRED entry where the processor offers it, legacy entry otherwise. User
interrupts (Intel) for ring completions, with a ring wake fallback for every
other processor. LASS assumed on. Supervisor protection keys are not relied
on. AMX state is lazy and per thread. Scalable IOV maps one PASID per driver
shard when a NIC offers it. Five-level paging allows sparse arenas. x2APIC
remains required (D-33). The test laptop has neither user interrupts nor
protection keys: every mechanism is developed against QEMU and the
fallbacks, and the speed checks that need those features wait for hardware
chosen later.

## 6. Research tracks

- **Service budgets across worlds.** Give two siblings equal budgets on one processor.
  Hold one at one runnable thread. Vary the other's threads, then its children, then the
  requests it sends to a shared service. Compare per-thread selection with selection first
  among siblings at each level. Measure CPU share, maximum gap between turns, p99 response
  time and device commands charged to each subtree. Include donated time and work a service
  finishes after its caller exits. A new thread or child must not mint service.
- **Recovery with requests in flight.** Keep a client outside a driver world. Restart the
  driver before submission, after device completion and after client acknowledgement. Then
  repeat with the client restored from an older snapshot. Check each external effect by
  request identity and record the longest pause. A driver generation identifies a connection.
  An operation needs an identity that survives reconnect.
- **Worlds sharing a process.** Worlds of one owner may share a process; a
  world from a different owner always gets its own hardened process. Each
  shared world is a domain: a kernel object inside the process with a
  memory protection key, its own handle table, arena, quota and kill, and
  an effect row checked by the compiler. It is entered only through a
  kernel gate, and every call resolves handles in the current world's
  table. The kernel
  checks the world's rights, not the process's, on every copy in and out; no
  register-restoring return path can change a world's key; no cross-world
  debugging. The study starts after Phase 8 and ends with a decision. Its
  first result is the attack suite: the known confused-deputy attacks on
  protection keys and the remote timing attacks on co-located tenants, run
  against the design. Its deciding measurement is ten thousand worlds as
  processes against one hundred processes of one hundred worlds, on memory
  and switch cost. No feature is called tenant isolation unless it is the
  process boundary or provably equal to it.
- **One address space for the machine.** Two domains share a ring over one
  object; if the saving over separate address spaces is under twofold on a
  ten gigabyte per second stream, the idea is retired.
- **Replay across processors.** Recorded worlds that share memory across
  processors, through a recorded schedule or recorded lock order.
- **A verified confidential-VM host.** After Phase 12, count exits per ten
  gigabytes of virtio traffic against KVM.
- **Per-tenant hardware queues** behind Scalable IOV hardware.

- **The cost of a short native job.** Compare a fresh world, an eligible clean clone and a
  long-lived worker within one trust group. Give each the same Rust computation and input.
  Separate loading, queueing, execution and reclamation. Account for failed starts, cancelled
  jobs, residual handles and the tail latency of a busy sibling. Keep reuse outside the kernel
  if the caller can obtain the same savings under the same limits.
- **What survives a change of owner?** Compare starting the same immutable program under fresh
  grants with restoring an eligible world for its original owner. A saved world can carry
  private state and authority. It cannot stand in for a clean program image. Check that a new
  invocation cannot use a previous caller's handles or read its private input. Keep lifecycle
  operations with the manager and tenant traffic on its own network (D-743 to D-745).
- **Where does recovery end?** Distinguish replay of one eligible program from comparing two
  implementations on captured inputs. Identify which outputs have already reached an external
  observer. A successful restore cannot retract those outputs. Require an application-level
  comparison before drawing conclusions about equivalent behaviour across implementations.
- **Does an acknowledged write survive a lost cache?** The recovery check kills the emulator and
  leaves the host's cache of the scratch disk in place. For the receipt, only the model loses
  power (`models/DurableReceipt.tla`). Give the check a block device that can drop every write no
  flush has covered. First remove the flush a replacement driver makes after it finds a receipt,
  cut the power right after its acknowledgment and require the check to fail. Then restore the
  flush, cut the power at each step of a batch and compare the disk with what the client was told.
  A missing acknowledged batch would reopen the receipt rule (D-820).
- **What can a recorded world claim?** Milestone 4 covers the rules of replay. This track asks
  which programs the claim covers. Compare the claim made today about every world that
  `WorldRecord` admits, which names what the processor leaves outside the log
  (`docs/statements.md`, Clock, Limit), with a claim about programs checked to use none of those
  sources. Record and replay one program for each source. The question is settled when one wording
  holds for all of them, or `WorldRecord` refuses the programs it does not hold for.
- **What does an answer rest on?** A caller cannot tell whether one machine or two hold the log
  its answer depends on. Compare two ways to say it. In the first, each reply names the log
  position it depends on and how many machines hold the log up to there. A recorded world is told
  neither today, so the trial must also show who adds them. In the second, the service publishes
  two numbers: the last position answered and the last that two machines hold. End one machine at
  drawn moments and check which answers the caller could have known were at risk. If both ways
  name the same answers, leave the replies as they are.

## 7. Where the code stands

Bedrock qualified through Phase 10 on December 14, 2026. Phase 11 captures a
cooperative leaf's continuations, drained rings and private memory handles.
`cargo xtask world-check` measures sixteen concurrent clones and resume from
the store on both supported NVMe block sizes, on the host's processor under KVM. The clone bar is
processor time, and each time is judged by its best of five boots.

Phase 12 has the guest engine, the guest object, and a ring 3 monitor and world manager that boot
and clone Linux boxes from the reference image that `cargo xtask linux-image` builds. A box can own
a PCI device behind the IOMMU and run it with Linux's own driver.
The VirtIO disk of a box is read-only. The kernel refuses to save, export or record a world with a
guest, so a box is copied only in memory and no other machine can take it over. The world manager
reads its orders from boot media alone.
`cargo xtask box-check --kvm` passed on December 21, 2026 at `759b5c1e`, with VirtIO devices and
with `--vmware-devices`. A stock Linux booted with network and block, sixteen clones of it ran
without booting, and two boxes drove one NVMe controller in turn, the second after the first was
killed. With `--microvm` at `6be1561d` on the same hosted Xeon 6975P-C, one level of virtualization deeper than
the microVM, three clones made with no other box running took 0.86 to 1.00 ms and the sixteen
beside each other ran for 0.86 to 4.4 ms each. Sixteen Firecracker 1.19.0 restores of a 128 MiB
guest took 2.6 to 4.3 ms.
`cargo xtask vmx-smoke` runs a small 64-bit guest through port access, interrupts, a freeze and
four clones. Compiling the image does not exercise VMX. The phase qualifies when
`cargo xtask qualify-vmware --boxes` accepts a fresh Workstation transcript. Workstation offers a
guest engine only while the Windows hypervisor is off.

At `ee00c91c` `cargo xtask qualify-vmware` accepted fresh Workstation boots of the self-test, 46/46,
and of the shipped machine. The self-tests, the four-CPU boot and the boot, degraded, store,
recovery and world checks passed there on hosted QEMU machines, and all six driver checks passed at
`de4a9033`. Verus checked every proven crate with
nothing assumed. TLC classified every model configuration as expected. The proofs of milestones 2
and 3 cover the rules in `libs/`. The kernel code that calls them is reviewed and booted, not proved,
and a store that stops answering during a world save has not been exercised.

At `c4b0202d`, `cargo xtask ci`, the four-CPU release boot and all six driver checks
passed on QEMU. The release and debug self-tests and the four-CPU boot each passed 46/46.
Fresh Workstation boots of both images passed `qualify-vmware`. The self-test passed 46/46
and the shipped terminal answered `help` and `ls`. The 12 Verus roots were unchanged from
`8d9c7f07`. The standard TLC results combine the unchanged cases from `9d38b89a` with
the current IdleRoot and ProcessExit runs. The wider Rehome searches remain inconclusive
as recorded in `docs/architecture.md`.

Phase 7:
- The root world exists with its arena, record and object pools, and each process with its handle
  table, ring and address space lives in it (`kernel/src/world.rs`, `kernel/src/handle.rs`,
  `kernel/src/queue.rs`). Child worlds are created, inspected and killed with their own arenas,
  keys and limits (`kernel/src/world/create.rs`, `kernel/src/world/teardown.rs`), and the kernel
  spawns programs into them. Teardown stops a world's threads through the list that links them in
  their records (`thread::stop_world`). User page tables are arena `Table` frames of the world
  named only by their links, and a shared ring, buffer 0 or time page keeps its holder count in an
  object frame of the world.
- Memory objects own their arena frames and seal read-only, or for execution against a code
  quota (`kernel/src/memory.rs`). Programs use `Map` and `Unmap` against their space's records
  (`kernel/src/queue/memory.rs`, `kernel/src/space.rs`). The loader can stage one sealed image
  initializer as private writable for a descendant launch. The child prepays a private frame and
  copies the initializer on its first write or at launch if the source cannot be shared (D-885).
  A shareable object moves to another world as a weak name and maps there through a mapper slot
  its creator prepaid; the owner takes every such mapping down before its frames go, and a dying
  world takes its own down before any of its processes releases its handles.
- The ring 3 loader parses and stages the named `witness.elf` module through the native ring. The
  shipped kernel maps the flat loader and keeps its mapper checks.
- A process runs many threads, each holding a binding its space counts
  (`wost/src/arch/x86_64/paging.rs`, `kernel/src/process.rs`), and one space operation runs at a
  time: a second answers `BUSY`.
- Each process has one fixed ring and timers expire only on kernel entry (`kernel/src/queue.rs`).
  Each world has its own clock page, precision, raw time right and random stream
  (`kernel/src/timepage.rs`, `kernel/src/world.rs`). The durable block writer and its replacement
  use the sequenced replay record in `native_abi::replay` (D-883). A recorded world's log uses
  the stream too.
- Channels carry messages and moved handles between endpoints in one world or across worlds,
  re-homing a moved endpoint into its reader's world (`kernel/src/channel.rs`), and a ring
  `ChannelCall` is answered once by a single-use reply right (`kernel/src/queue/call.rs`). Registered buffers
  carry descriptors beside buffer 0 (`kernel/src/queue.rs`), and threads call, receive and reply
  synchronously, handing the processor to a waiting server that the caller pays for
  (`kernel/src/queue/call.rs`, `kernel/src/thread.rs`). The ring 3 supervisor hands both ends
  of a channel to a successor after tearing down their source world. The successor drains both
  inboxes in order and sends a fresh message over the same channel.
- Programs spawn processes from staged spaces into their own world or a descendant and wait for
  them (`kernel/src/process/spawn.rs`, `kernel/src/queue/process.rs`). Before construction a
  spawn reserves its thread quota, arena frames and one guarded task stack slot. A later refusal
  still unwinds the launch and restores the caller's staged space and bootstrap endpoint.
  The kernel copies the named Limine
  modules under D-775 and boots the ring 3 loader. The loader starts the supervisor, which observes
  the arena refusal, checks the sibling's frame counts and observes both echo and fault endings.
  The supervisor handles local world lifecycle for these witnesses (D-876).
- The supervisor enumerates the mounted FAT root through `ReadDirectory`. One FAT sector advances
  per request, and each continuation belongs to the directory and world that received it.
- The supervisor delegates the keyboard, console and boot directory to a ring 3 terminal.
  The terminal edits a command line using `ReadInput` and `WriteConsole`, and offers `help` and
  `ls`.

Phase 8:
- Each CPU selects by subtree service, then by thread deadline within the chosen world.
  Synchronous call chains and file work carry the client's CPU account (D-815, D-816).
  A move carries the debt of inactive branches (D-857). Group weights and the share of
  simultaneously active branches across processors remain open in section 8.
- The two- and four-processor self-test machines report completed CPU service for two
  continuously runnable sibling worlds. One can run on half the processors. The other
  competes there and uses the remaining processors through its descendants. With equal
  machine-wide weights, the two could receive equal service. Independent processor
  selection gives the wider sibling roughly three times the service. The measurements
  are observational. A second sample projects CPU service while a sole runnable worker
  keeps its interval open (D-880). Run `cargo xtask test-boot --release` for two processors
  or add `--four-cpus` for four.
- Generic `unmap` returns an `Unmapped` token that holds the detached frames. The caller releases
  the token after unlocking, as it does for task stacks and device ranges.
- Paired roots retain PCID pairs on processors with PCID and INVPCID. Shootdowns cover both tags
  on processors retaining the address space (D-783). An idle task keeps the user root it finds
  loaded, and a reclaim waits for every processor to leave the root (D-887).
- A cross-world channel write pins its peer's world through a per-processor publication slot
  (D-782). `cargo xtask ipc-bench` builds a separate machine with the former shared count for
  comparison. Add `--per-cpu-pins` for the kernel's publication slots or `--quiescent-pins` for
  the sequence snapshots from D-781. The serial log reports throughput, reclamation time, online
  processors and the mask sampled by senders. Use `-- -smp 4` to run any of the modes in QEMU.

Phase 9:
- VT-d installs a deny-all boundary per segment-zero DRHD and routes requesters against
  the sealed PCI topology (D-796). Each unit holds eight domains. The boot gates exercise
  concurrent VirtIO and NVMe DMA on one unit. Driver-world ownership remains open for the
  other devices.
- A foreign mapper for a queue must belong to the admitted driver world generation.
  A sibling with the handle cannot map it. Uncertain revocation retains the loan.
  The mapper and drain protocol has a bounded TLC model (D-858, D-861).
- Each VT-d unit uses a persistent invalidation queue for translation caches, interrupt entries
  and DMA drains (D-791). Each live domain has room for sixteen exact-requester interrupt routes
  with physical processor destinations (D-799).
- Unmap and mapping rollback reclaim empty second-level tables after a DMA drain (D-797).
  A live domain reuses those slots in its own table arena.
- Segment-zero PCI configuration uses verified MCFG windows after early takeover (D-795).
  VirtIO transport and MSI-X geometry are discovered through conventional capabilities.
- VirtIO block runs per-core queues in one driver process (D-799). The read-only restart
  witness fills all 32 request slots on each active queue after reconnect (D-803). The QEMU
  scratch witness streams writes and measures three recoveries with kills a second apart.
  It verifies receipts and restores client state after a whole VM dies (D-820, D-821).
  NVMe retains its domain. `cargo xtask recovery-check` also requires all six pauses
  from kill through durable acknowledgment to be under 50 ms. This has missed the bound
  under TCG. The functional boot check alone cannot sign off recovery latency.
- VirtIO network runs per-core receive/transmit pairs in a fenced process (D-807, D-828).
  `cargo xtask net-check` exchanges batches of 32 Ethernet frames with an isolated QEMU
  socket peer across two driver generations. `cargo xtask net-bench` compares four pairs
  in the kernel and fenced modes and exercises reconnect on all four (D-829).
  The comparison needs Linux with `/dev/net/tun`, unprivileged user and network namespaces,
  and Python 3 to provision the isolated Ethernet peers.
- `cargo xtask e1000e-check` uses an Intel 82574L with one fenced receive/transmit pair
  (D-836, D-841). It compares batches of 32 frames in the kernel and fenced modes using
  each of four CPUs in turn, over fifteen boots (D-972). Each boot wraps both rings, kills a driver with an armed
  receive descriptor and reconnects with the same client loan (D-842).
- `cargo xtask block-bench` compares the kernel and fenced VirtIO block paths in three
  four-processor QEMU boots. Each mode runs four producers using the same batch code. The
  kernel executor retires the read-only device before the fenced driver acquires it (D-805,
  D-806). The median paired throughput ratio must be within ten percent at batch 32.
- Claims are linear tokens never dropped, and uncertain outcomes park in write-only statics
  (`kernel/src/pci.rs`, `kernel/src/iommu.rs`, `kernel/src/nvme.rs`). Restartable drivers need a
  revoke that cannot be refused.
- `cargo xtask nvme-bench` compares four polled hardware queues with four pinned producers
  in a driver process (D-832, D-843). It checks both native block sizes, rejects stale and
  out-of-range reads, and verifies the exact sector charge before and after world teardown.
  Boot reserves optional queue pairs with the selected controller. A healthy pair can be
  lent again. After a read timeout, a fresh root grant can clear and reuse the same queue
  memory once the controller is quiescent and every old grant is gone (D-848, D-882).
  An uncertain shutdown, stale mapping or identity mismatch prevents readmission.
- Qualification requires all device comparisons within the ten percent band. The four-pair
  TAP run and VMware qualification need their respective hosts. The 82574L check has one
  active hardware pair and cannot demonstrate four concurrent pairs.
- All six checks passed again on December 14 at `436b161b` after the TAP relay lifetime
  fix. Median fenced throughput relative to the kernel was 101.1% for the 82574L, 95.90%
  for VirtIO block, 95.01% and 94.92% for NVMe with 512-byte and 4 KiB blocks, and 103.34%
  for four-pair VirtIO network. All six recoveries took 24 to 36 ms. These are QEMU results.

Phase 10:
- The normal NVMe path bounds reads by MDTS and uses PRP lists for 512-byte and 4 KiB blocks
  (D-819). A separate provisioned range permits writes, flush and normal shutdown (D-831).
  FAT32 stays read-only. File seeks yield after at most twelve table reads per turn (D-811).
  A lookup yields between components and directory sectors (D-818).
- `cargo xtask store-check` publishes the flat ring 3 loader and a one-chunk clone, checks
  physical deduplication, and boots the loader recovered by SHA-256. It checks a damaged
  image, a damaged mounted index, damaged roots, a malformed partition, both guards,
  reassignment and sparse reads after reboot (D-833, D-844, D-854, D-872). Only disposable
  QEMU disks receive storage authority.
  The scratch client's small checkpoint and receipts continue to use the VirtIO write path.
- A ring 3 server handles mutable tmpfs operations for one client world (D-827).
  The compatibility VFS, static boot files, devfs and FAT worker remain in the kernel.
  A read-only store boot can delegate an immutable image to another world by handle.
  The client pays for reads and cannot open other digests. Moving the remaining file
  interfaces to services, general provisioning and real disk admission remain open.
- Each world funds eight file-work slots. Shared file work keeps the payer captured at
  admission. Direct NVMe reads and file turns charge the same device service tree.
  Explicit bandwidth reservations remain open.

Phases 13 to 18:
Phases 13 to 16 and a part of Phase 18 are built and run. None of these phases is complete.

On December 22, 2026 at `0b0b5451` every step of `cargo xtask ci`, the four-CPU boot, all six driver
checks and the crash log, replay, durable, echo and recovery checks passed on hosted QEMU machines.
On the hosts' own processors `world-check --kvm`, `vmx-smoke` and `box-check --kvm` passed, the last
also with `--vmware-devices`. Fresh Workstation boots of the self-test, 47/47, and of the shipped
machine passed `qualify-vmware`. Verus checked every proven crate with nothing assumed. TLC
classified every model configuration as expected, the widest search at `033db696` with the same
model files.

On the same day at `842434af`, with two machines and a fix to how a thread finds itself (D-1133),
all of these checks, the proofs and both Workstation machines passed again, and `takeover-check`
passed with eleven seeds. No model file had changed.

The witnesses of Phases 13, 15 and 16 are machines of their own and have run on QEMU only. A
Workstation boot covers their kernel code only as far as the self-test does. Each list below ends
with what the phase still lacks.

Phase 13:
- A receive and transmit pair of a card is a handle a driver's world can hold, its interrupt
  completes a ring operation, and one `RingWait` covers it beside a process-local event
  (`kernel/src/queue/network.rs`, `kernel/src/queue/event.rs`).
- `libs/net-core` is the protocol core: Ethernet, ARP, IPv4, ICMP echo, UDP and TCP, with no unsafe
  code, no allocation and one state value for each tenant. `libs/packet-ring` carries frames and
  stream bytes between programs that do not trust each other.
- `bedrock-network` runs the fenced VirtIO card or the 82574L in one world and every tenant's stack
  in another. Programs in worlds of their own hold sessions and use TCP listeners and connections
  (`libs/socket-abi`). Tenants share the card and the service by credit in bytes, a listener moves
  from one program to the next with its unread claims, and a tenant ends with its last program.
- `cargo xtask echo-check` is the witness: TCP from the host to two tenants on each card, a listener
  handed on under load, and a third tenant whose programs flood, forge and break the protocol and
  look for the others' bytes.
- For each frame on the 82574L that check counted 0.15 to 0.17 kernel entries of the driver, 0.09 to
  0.10 of the stack and 0.06 of the echo program, and 1.5 copies by the stack.
- Open in the phase: outgoing connections and datagram sockets for programs, SYN cookies, user
  interrupts, vmxnet3 and cloud cards. The witness runs on QEMU only.

Phase 14:
- `libs/extension-form` holds the typed form, its checker and an assembler, and
  `libs/extension-code` its emitter. A program's running time is bounded by its type, and the
  emitter refuses a program whose machine code could run longer than the checker allowed.
- `ExtensionLoad` turns a checked program into sealed ring 0 code charged to a code quota, and
  `ExtensionAttach` makes it the rights policy of a world. Every derivation of a handle in that
  world asks it (`kernel/src/policy.rs`).
- The network driver runs a tenant's packet filter at ingress, in ring 3, on its private copy of the
  frame. Its world gets code pages out of its parent's quota (`witness/rt/src/ingress.rs`).
- `libs/ebpf-form` translates a subset of eBPF into the form at build time or later. The rights
  policy and the packet filter each exist in both, and nothing downstream trusts the translation.
- Open in the phase: the proof of the checker's rules.

Phase 15:
- `WorldRecord` makes a clone of a snapshot whose every input through the kernel goes to a log in
  the format of `native_abi::replay`, served time and randomness included, and with a flag replays
  such a log.
  `LogAdvance` hands the log over in parts, as a standby would take it. A recorded world has one
  process and one thread, and none of the operations a log cannot cover.
- `WorldDigest` hashes a snapshot. `cargo xtask replay-check` records two programs, replays each a
  hundred times and requires equal digests and endings and the exact record of each altered byte. It
  also replays a program that calls out of its world while its log wraps and is handed over in parts.
- A recorded world's log names each later snapshot of it, and a replay can begin at any of them.
  `WorldExport` and `WorldImport` carry a snapshot to another machine, whole or as an increment over
  one that is there (`libs/native-abi/src/snapshot.rs`), so a log replays where its world never ran.
  A machine whose processor differs in what a world can see refuses the snapshot.
- Open in the phase: a recorded world with more than one process or thread, and an import between
  two processors that really differ.

Phase 16:
- A recorded world hands over every input it logged before anything that depends on one leaves it,
  and `LogTakeOver` lets a replay go on live where the handed log ends, with a new peer behind its
  outside endpoint and the same log (`kernel/src/world/recording/replay.rs`).
- `libs/takeover` decides which machine answers. In a pair a frame leaves only once the standby
  holds the log it depends on. A machine alone lets its frames out at once, and its loss is the loss
  of the world. An arbiter outside both machines grants each term once, so a machine that lost its
  term answers nothing new.
- `bedrock-takeover` runs on both machines and keeps one TCP server alive. It sends the log as it is
  written and later snapshots as increments, and a machine that comes back joins as the standby.
- `cargo xtask takeover-check` is the witness: two QEMU machines on one host with the arbiter and a
  TCP client. It kills, stops and cuts off machines and cuts the link at drawn moments and judges
  the frames themselves. At `842434af` eleven seeds passed. In each, one connection outlived every
  loss, no byte was wrong, no acknowledged input was missing and the state digests agreed.
- On hosted machines with nested KVM the median answer took 0.5 to 1.4 ms from a machine alone, 1.4
  to 2.9 ms with a standby that keeps the log and 1.8 to 3.8 ms with one that replays it, and at p99
  1.9 to 4.7, 3.6 to 7.0 and 4.8 to 8.6 ms. After a loss the service answered again in about 3
  seconds, nearly all of it the time a machine waits before it asks for the term.
- `cargo xtask durable-check` keeps the witness on one machine, where the memory of a dead server is
  copied and not sent.
- Open in the phase: two hosts in place of one, a Workstation boot of the pair, placement and
  rerouting. A machine that dies between asking for a term and learning that it has it leaves the
  world without a successor.

Phase 18:
- A panic, with the newest trace records of each processor, goes to a reserved region that the next
  boot reads, reports and hands to its first program. `cargo xtask crash-log-check` is its witness.
- Each processor keeps its last 1024 events in a ring that never stops (`libs/trace-ring`), and a
  ring 3 program reads them with `TraceRead`. `WorldMetrics` counts gate calls, switches, faults and
  channel traffic for each world. No operation lists the worlds, the operations a world has in
  flight or the calls it has taken and not answered.
- Not started: A/B boot and kernel-to-kernel boot.

Later phases:
- The platform is two hypervisors gated by a private `WZDH` table and their CPUID identity, with one
  DRHD, no RMRR and two VMware devices admitted by id (`kernel/src/iommu.rs`,
  `libs/pci-config/src/fence.rs`). Storage requires VT-d, AMD-Vi has no backend, and devices see
  physical addresses. Real hardware needs rules by device class.
- Without enhanced IBRS nothing mitigates branch-target injection from ring 3, and there is no BHI
  or SSBD handling (`libs/x86-cpuid`).
- The host tool's QEMU boots are verified on Linux; on the Windows host it has only been compiled
  and unit-tested.
- Calibration and the watchdog use the PIT even on systems reporting a CPUID rate (D-814).
  Startup checks PIT status (D-873). The watchdog treats terminal counts as inconclusive
  and uses a lower bound for private scheduler progress after revocation (D-877).
- The toolchain and the `limine` 0.5.0 pin change only when a concrete need forces it.

## 8. Open decisions

| Decision | Decided when | Input |
|---|---|---|
| When worlds carry their own stack over their own queue | After Phase 13's counts | Per-packet entries and copies against the stack service; a durable world needs its connection state in its own memory |
| GPU device for Phase 19 | Before display work | VMware's SVGA and a driver world against the laptop's Gen 9.5 |
| Who draws the screen: a small Bedrock compositor showing one world at a time, or the GPU passed to one Linux world that is then trusted with every pixel | Before Phase 19's display work | The laptop's display path and what a passed-through GPU can show of other worlds |
| Who owns input, and whether one key always reaches Bedrock whatever a world does | Before Phase 19's input work | The laptop's I2C-HID and i8042 paths |
| The control system's protocol: wire format, versioning, key type, how the key is installed and rotated, and what a refused order answers (D-744) | Before the world manager takes remote orders | Phase 13's stack service and the key types `wost` can check |
| Which queue the world manager holds on the stack service to hear the control system, and how its listener is limited | Before the world manager takes remote orders | The stack service's socket interface |
| How general writable block grants preserve zero-on-reuse (D-748) | Before issuing writable block grants | The store provides zero-on-read through sparse manifests and retires both old roots before reusing blocks (D-833). Raw grants need a separate admission and reuse policy |
| Cloud NICs (virtio-net, ENA, gVNIC) | At a named deployment | That deployment |
| Service across processors | Before worlds of different owners share processors | How weights derive from budgets and how simultaneous activity on several CPUs shares one budget |
| Ring version 2: unsolicited records for signals and scheduler notices (D-80, D-181) | At Phase 17 | Coalescing and overflow rules |
| A bounded runner for static Linux binaries, at most about eighty system calls, with fork, control groups, ptrace and io_uring never offered | Late, after the planned phases | Phase 12's clone measurements: whether a cloned box is too heavy for small static servers |
| Hardware for the user-interrupt and protection-key checks | When a phase needs them | Cost at that time |
| The directory name of the ring 3 base that `witness/` grows into, and the world manager's crate name (D-743) | When the base gains its first program that is not a witness | What the base holds by then |

## 9. What stays out

Hard real-time. A second architecture. Any compiler, parser or language
runtime inside the kernel beyond the extension checker and emitter. Full
Linux compatibility. Device access without an isolation domain. Dual-mapped
executable memory. Native drivers outside the speed path. Resource
disaggregation, far memory and pointer-capability hardware until the
hardware ships.
