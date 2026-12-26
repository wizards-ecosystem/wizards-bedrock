<h1 align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/assets/bedrock-logo-dark.png">
    <img src="docs/assets/bedrock-logo.png" alt="The Wizard's Bedrock" width="420">
  </picture>
</h1>

Bedrock is a capability-based Rust kernel for x86_64 and UEFI that treats a whole running workload
as one object. That object is a world: a nesting group of processes with its memory, handles, rings,
clock, randomness and budget. The kernel creates, freezes, clones, records, replays and destroys a
world whole. A world starts with nothing and reaches only the handles it was given.

- **Clone and resume.** A world of four processes is cloned in under a millisecond of processor time
  and resumed from NVMe in under ten milliseconds. `cargo xtask world-check --kvm` requires both, in
  the best of five boots.
- **Linux boxes.** Linux boots once as a guest inside a world, on Intel VMX with nested paging.
  Further boxes are copy-on-write clones that run without booting. A box can own a PCI device behind
  the IOMMU and drive it with Linux's own driver.
- **Record and replay.** The kernel logs every input it hands to a recorded world of one process and
  one thread. A program whose inputs all come through the kernel replays to the same state digest.
- **Takeover.** Two paired machines and an arbiter keep one recorded TCP server alive. When one
  machine is lost, the other goes on from the log, and the client's connection continues with every
  acknowledged input kept.
- **Fenced drivers.** Ring 3 processes drive VirtIO, NVMe and Intel 82574L queues, with DMA confined
  by VT-d.
  `cargo xtask recovery-check` kills a VirtIO block driver under a write stream and requires each
  restart in under 50 ms with every acknowledged write intact.
- **Networking.** Each tenant has its own TCP/IP stack in ring 3. Tenants share a card by credit,
  and a listener moves between programs with its unread connections.
- **Checked extensions.** A checker admits typed programs with bounded running time as the rights
  policy of a world or as a packet filter. A subset of eBPF translates into the same form.
- **Image store.** Checksummed copy-on-write images live on NVMe, addressed by SHA-256. The kernel
  publishes a loader by digest and boots it, and can lend one immutable image to another world.

The `kernel/` crate has no hand-written `unsafe`; privileged operations sit behind the safe API of
`wost/`. Verus proves the core rules in the `libs/` crates the kernel calls, over the same source
that is built, and TLA+ models check the concurrent protocols.

Bedrock runs on QEMU and VMware Workstation virtual machines with x2APIC and VT-d.
[Limine](https://github.com/limine-bootloader/limine) enters the kernel in long mode from a
read-only FAT32 boot volume. A ring 3 loader then starts the boot supervisor and terminal.

## Quick start

Install [rustup](https://rustup.rs) and QEMU 9.2 or later with its EDK2 firmware. The first build
installs the pinned toolchain from `rust-toolchain.toml`.

```
git clone https://github.com/wizards-ecosystem/wizards-bedrock.git
cd wizards-bedrock
cargo fetch --locked
cargo xtask build --release
cargo xtask run
```

At the `bedrock>` prompt, type `help` for commands or `ls` to list the mounted boot volume.

On Windows, install rustup with the GNU host (`rustup-init -y --default-host
x86_64-pc-windows-gnu`) and QEMU with `winget install SoftwareFreedomConservancy.QEMU`, then open
a fresh terminal. The runner finds QEMU through `QEMU` (the executable), then `QEMU_DIR` (its
directory), then `C:\Program Files\qemu` on Windows, then `PATH`. It looks for
`edk2-x86_64-code.fd` beside the emulator and under its installation's `share/`;
`QEMU_FIRMWARE_CODE` and `QEMU_FIRMWARE_VARS` override the search.

## Building and running

```
cargo xtask build --release    compile the kernel and check the linked image
cargo xtask image              write target/bedrock.img
cargo xtask run                boot the shipped image in QEMU, serial on stdio
cargo xtask test-boot          boot the self-test kernel and read its verdict
cargo xtask store-check        recover a loader by digest on 512-byte and 4 KiB NVMe
cargo xtask qualify-drivers    run all six driver checks serially and retain every failure
cargo xtask world-check --kvm  clone a world sixteen times and resume one from NVMe
cargo xtask recovery-check     require each durable VirtIO restart in less than 50 ms
cargo xtask block-bench        compare four VirtIO block queues at batch 32
cargo xtask nvme-bench         compare four NVMe queues on both block sizes
cargo xtask e1000e-check       compare fenced and kernel 82574L on four CPUs in turn
cargo xtask net-check          exchange Ethernet batches across a fenced driver reconnect
cargo xtask echo-check         echo TCP through two tenants' stacks beside a hostile one, on both cards
cargo xtask crash-log-check    panic, reset the machine and require the next boot to report it
cargo xtask replay-check       record five programs and replay each from its log
cargo xtask durable-check      kill a TCP server's world mid-stream and go on from its copied log
cargo xtask takeover-check     lose machines and links under one TCP connection two KVM machines serve
cargo xtask net-bench          compare four-processor VirtIO networking on Linux TAP
cargo xtask vmware             generate vm/self-test/ (or --shipped, --boxes for a Linux box)
cargo xtask vmx-smoke          run a small 64-bit guest and four clones under QEMU with nested VMX
cargo xtask box-check --kvm    boot a Linux box, clone it sixteen times and check every copy
cargo xtask linux-image        write the reference Linux kernel, initramfs and root to target/linux/
cargo xtask linux-image-plan   plan a bzImage's guest load and 64-bit entry for a RAM size
cargo xtask ipc-bench          generate vm/ipc-bench/ for cross-world channel throughput
cargo xtask debug              open the debug kernel at kmain in GDB (`GDB`, or gdb on PATH)
cargo xtask help               every task
```

`cargo xtask run -- ARGS` passes `ARGS` through to QEMU.

`cargo xtask ipc-bench --per-cpu-pins` generates `vm/ipc-bench-per-cpu/` to compare with
`vm/ipc-bench/` on the same host. `cargo xtask ipc-bench --quiescent-pins` generates
`vm/ipc-bench-quiescent/` with the quiescent-point protocol.

Never set `RUSTFLAGS`. It replaces the `[target.x86_64-unknown-none]` rustflags in
`.cargo/config.toml`, and the kernel then links without `code-model=kernel` and no error. Pass
lint flags after `--` instead.

`cargo build --workspace` does not work, because the kernel crates build only for
`x86_64-unknown-none`. Bare `cargo check`, `clippy` and `test` cover the host crates through
`default-members`, and three aliases reach the kernel: `cargo kcheck`, `cargo kclippy` and
`cargo kbuild` (a release kernel build).

## The gate

`cargo xtask ci` is the gate. The owner runs it when they choose, and a release needs it green
on the exact commit.

| Step | Task | What it requires |
|---:|---|---|
| 1 | `fmt --check` | formatted source |
| 2 | `clippy` | no lint on the host graph or the shipped, self-test, VMX, device, crash probe and IPC kernel graphs |
| 3 | `test` | host tests pass |
| 4 | `supply-chain` | every locked crate has a reviewed license row in `supply-chain/inventory.txt` |
| 5 | `verify-vendor` | every vendored binary matches its `CHECKSUMS` digest |
| 6 | `test-boot --release` | the self-test kernel's verdict passes |
| 7 | `test-boot --debug` | the same with overflow checks on |
| 8 | `boot-check --release` | the shipped image settles with no panic, runs ring 3 and reads an injected key |
| 9 | `degraded-check --release` | a machine without x2APIC and one without an IOMMU each refuse what they must |
| 10 | `store-check` | fifteen cold boots check partition, root and index refusal, publication, corruption, recovery, reassignment and delegated reads |

The performance checks run outside CI. `qualify-drivers` runs each gate once, continues after
failures and exits unsuccessfully if any gate failed or lacked its required host backend. `recovery-check` applies the strict latency threshold
after both disk inspections and the interrupted VM boot. `net-bench` needs Linux TAP and private
network and user namespaces. The 82574L comparison drives one pair at a time.

Outside the gate are `model-check` (TLC over `models/`, needs Java), `verify` (Verus over the proven
`libs/` crates, needs the build `tools/verus/VERSION` pins), `vmware` and `qualify-vmware` (generate,
boot and check the VMware machines), and `debug`. The hosted workflow in `.github/workflows/` runs
a subset of the gate when started from the Actions tab. Set `quickstart_only` to check the Windows
GNU fetch and release build with empty Cargo and rustup homes.

`cargo xtask qualify-vmware` checks the transcript against the identity in the generated image.
The self-test and shipped machines require threads on all four processors and a mounted NVMe
boot volume.

Two workflows run the slow checks on hosted machines when dispatched: `Machine checks` takes a list
of task lines, one machine each, and `Proofs` runs `verify`.

`cargo xtask vmware --boxes` generates `vm/boxes/`, which runs the orders of `box-check` on
VMware's devices, and `cargo xtask qualify-vmware --boxes` checks its transcript. It needs nested
virtualization, the NAT network, `target/linux/` from `cargo xtask linux-image` and 4 GiB of free
disk. On a Linux host the account that runs Workstation may also need write access to `/dev/vmnet8`,
since the boxes send from addresses of their own. `cargo xtask box-check --kvm --vmware-devices` runs
the same drivers in QEMU.

The one-processor VMX witness is separate. `cargo xtask check` and `cargo xtask clippy` compile
it without booting it. To exercise it, run `cargo xtask vmx-smoke` on Linux with nested Intel VMX
and read/write access to `/dev/kvm`. The command checks KVM access and locates QEMU and its
firmware before building the image. On Workstation, generate `vm/vmx-smoke/` with
`cargo xtask vmware --vmx-smoke`, boot its machine with nested virtualization available, then run
`cargo xtask qualify-vmware --vmx-smoke` from the same revision. Generate in a clean checkout:
generation recreates the VM directory. A pass requires the guest and its clones, a fresh transcript for
that image, and a matching rebuild.

## Layout

```
kernel/          the kernel binary; no hand-written unsafe
wost/            the privileged framework for low-level kernel operations
libs/            hardware-free no_std libraries, tested on the host
xtask/           build, image, QEMU and VMware runners, the gate
witness/         the ring 3 programs and their runtime
boot/            limine.conf and the digest-pinned Limine UEFI binary
models/          TLA+ models of rings, calls, wakeup, shootdown, freeze, clone, DMA loans and more
tools/tla/       the digest-pinned TLC jar
tools/verus/     the Verus pin `cargo xtask verify` checks and the recipe that builds it from source
supply-chain/    license inventory, pinned Linux image inputs, third-party notices and license texts
docs/            architecture, statements, conventions, roadmap and decisions
```

| Library | Owns |
|---|---|
| `acpi-tables` | RSDP, XSDT, MADT, DMAR and the platform DMA tables, validated before use |
| `address` | physical addresses below the page-table limit |
| `bedrock-sha256` | SHA-256 over resident and streaming bytes |
| `boot-record` | the versioned one-line records a boot is judged by |
| `box-order` | orders to start, clone, stop and kill boxes, some with a device of their own, authenticated and never replayed |
| `box-platform` | the devices a Linux guest sees: interrupt controller, timer, serial port, clock, power ports, PCI, virtio and ACPI tables |
| `box-queue` | the rings, buffers, disk requests and network frames a Linux guest writes, decided before the devices use them |
| `channel-state` | inbox rings, bounded reader queues and the call cell machine |
| `checkpoint` | copy-on-write checkpoints for a fenced extent |
| `dma-loan` | which processes may map memory lent to a device, and when a drained loan can be reused |
| `e1000e` | Intel 82574L register and descriptor operations |
| `e1000e-queue` | 82574L ring cursors and descriptor completion |
| `ebpf-form` | the translation of a subset of eBPF into the typed form of an extension |
| `eevdf` | virtual-deadline scheduling arithmetic |
| `elf64` | ELF64 headers, loadable segments and static position-independent images with relative relocations |
| `entropy` | ChaCha20, BLAKE2s and the seeded random generator state |
| `extension-code` | the x86-64 machine code of a checked extension |
| `extension-form` | the typed binary form of an extension, its checker and its assembler |
| `fat32` | a read-only FAT32 reader over any sector source |
| `frame-space` | the physical frame bitmap |
| `guest-cpu` | the CPUID answers, control registers, MSRs, events, nested tables and device rules of a Linux guest's processor |
| `handle-space` | handle encoding and quotas |
| `image-authority` | the binding of an image lookup to its reservation and digest, and the bounds of a read |
| `image-store` | checksummed copy-on-write images on a bounded extent |
| `linux-boot` | a bzImage's and initrd's guest placement, boot parameters and 64-bit entry tables |
| `lock-order` | lock ranks checked by type, the equal-rank pair rule and the held-rank word |
| `memory-map` | a bounded firmware memory map that refuses rather than truncates |
| `memory-object` | memory object state words, code quotas, mapping records, mapper slots, placement and the packed form of a saved world |
| `mmio-range` | checked offsets for repeated MMIO accesses |
| `native-abi` | every value that crosses ring 3: calls, errors, the entry block, ring layout, rights, the time page and fixed addresses |
| `net-core` | Ethernet, ARP, IPv4, ICMP, UDP and TCP wire formats, read as hostile input, the TCP connection, and one stack value per tenant with its sockets |
| `nvme` | NVMe registers, partitions and commands |
| `nvme-queue` | queue geometry, completion decoding and batch retirement |
| `object-pool` | object slot indices, generations that retire, strong counts and page arithmetic |
| `order-tree` | an intrusive augmented AVL tree over records the caller stores, with a one-descent pick; it requires the keys in one tree to be strictly ordered, so wrapping deadlines must lie within half the ring |
| `packet-ring` | one-way message rings in memory shared with an untrusted peer, and when to wake it |
| `panic-record` | escaped, framed panic records and the checksummed form that survives a reset |
| `path-walk` | paths that cannot name an ancestor |
| `pci-config` | configuration-space addresses, capability lists, BARs, claims, topology and which function a guest may own |
| `pixel` | colour and framebuffer offset arithmetic |
| `port-space` | I/O port reservations, including wide accesses |
| `ps2-keys` | PS/2 scancode sets 1 and 2 and the US layout |
| `register-bits` | register width conversions |
| `ring-proto` | ring index arithmetic and shared layout |
| `service-tree` | hierarchical CPU and device service across worlds |
| `slab-layout` | heap size classes |
| `socket-abi` | the layout of a socket session between a program and the network stack, its requests, events and claims |
| `stack-layout` | guarded stack geometry |
| `store-publication` | the image store's publication order, allocation, manifest pages and index |
| `takeover` | which machine may let a frame out, acknowledge, claim and hold a term when a world's machine is lost, and the messages that carry it |
| `timebase` | ticks to nanoseconds by multiply and shift |
| `tmpfs` | mutable files owned by a ring 3 server |
| `tlb-generation` | shootdown generations, CPU sets, PCID slots and acknowledgements |
| `trace-ring` | trace records and the per-processor ring that overwrites its oldest and counts what a reader lost |
| `trap-cause` | exception vector and error-code decoding |
| `virtio` | VirtIO PCI transport descriptions |
| `virtio-queue` | VirtIO completion decoding and batch retirement |
| `vtd` | VT-d registers, tables and invalidation |
| `wake-state` | the thread wake word and wake placement |
| `world-tree` | world clock arithmetic, world and process state machines, paths, descendant sets, budgets and teardown order |
| `x86-apic` | local and I/O APIC encodings |
| `x86-cpuid` | CPUID leaves, capability MSRs and the speculation policy |
| `x86-paging` | four-level page-table entries |
| `x86-pit` | 8254 commands and calibration arithmetic |
| `x86-tables` | GDT, IDT, TSS and user-return encodings |

## Read next

- [docs/architecture.md](docs/architecture.md): how the kernel works today.
- [docs/statements.md](docs/statements.md): what must be true of each core piece, which the proofs are
  stated against.
- [docs/conventions.md](docs/conventions.md): how code and docs are written here.
- [docs/roadmap.md](docs/roadmap.md): the plan, and where the code stands against it.
- [docs/decisions.md](docs/decisions.md): the decisions that still govern the kernel.

Outside contributions arrive through forks and pull requests ([CONTRIBUTING.md](CONTRIBUTING.md)).
Report vulnerabilities privately ([SECURITY.md](SECURITY.md)). Bedrock is MIT licensed
([LICENSE](LICENSE)).
