# Planning a Linux box image

Use an x86-64 relocatable Linux `bzImage` for a standard PC with boot
protocol 2.12–2.15. For example:

```text
cargo xtask linux-image-plan path/to/bzImage 256 "console=ttyS0"
```

The second argument is guest RAM in MiB. The quoted command line is
optional. The command reports which file bytes to copy, where they fit in
the guest, the space the kernel needs to start, and the entry address.

The planner also stages two complete pages in memory: a 4 KiB Linux
`boot_params` page and a zero-padded command page. It builds the guest
memory map itself, reserving the boot pages and the legacy PC memory
hole. It rejects incomplete headers, kernel ranges that do not fit,
and command lines that cannot be represented without truncation. This
profile supports at most 3 GiB of guest RAM, with no EFI, setup-data
links or separate initrd.

The planner supplies the 32-byte boot GDT at guest address `0x3000`
and reserves its page in the memory map. The code and data selectors are
`0x10` and `0x18`; the initial instruction pointer targets the kernel
entry, RSI points to the parameter page, and interrupts start disabled.

The planner writes four-level x86-64 page tables into eight caller-provided
4 KiB pages. Their guest placement is `0x4000..0xc000`, reserved in E820;
`CR3` is `0x4000`. One root and one pointer table cover three possible
1 GiB directories. Up to three small-page tables cover the boot metadata
and the kernel window's partial leading and trailing 2 MiB regions.

Only the boot pages (including these tables) and the rounded kernel
initialization window are identity-mapped, with supervisor read/write
entries. Full aligned interior spans use 2 MiB leaves. Page zero and the
gap up to the kernel stay unmapped. These are temporary guest boot
tables, not nested translation or a kernel permission policy.

The command remains a header-only planner. With the complete image,
`linux_boot::load_guest(image, command_line, guest_ram)` instead stages
the boot pages, GDT and page tables at their guest addresses. It copies
only the protected body from the image, ignoring setup sectors and
trailing bytes, and clears the rest of the kernel initialization window.
The image itself supplies both the header and the body; invalid input
leaves the destination unchanged.

The caller supplies exclusively owned RAM indexed from guest physical
address zero. Memory outside the boot data and kernel window is left
untouched: provision clean pages before exposing that RAM to a guest.
Neither path authenticates an image, installs nested translation, sets a
vCPU's state, or boots Linux.

## Kernel admission (design)

For frame-backed RAM, `GuestImagePages::prepare` takes a complete immutable
image, a backing limit and eleven pages of caller-owned scratch.
`fill_page` writes one aligned 4 KiB destination at a time. It does not
allocate a frame, install a mapping or create a virtual processor.

Use the existing image-store path rather than adding another Limine boot
module. The loader already receives an optional image-store grant.
[`ImageOpen` and `ImageRead`](../kernel/src/queue/work.rs) resolve handles
and send reads through the paying world's file worker. A future stage-only
request belongs next to them: accept a readable stored-image handle, charge
the caller's world, and return an inert staged-image handle. Reading an
image must not grant authority to stage it in someone else's world.

Two pieces are missing before that request can be exposed:

- **Read by range.** The mounted store supplies a length and checked
  range reads, not a contiguous slice. Plan from the header and exact
  stored length; fill the kernel body from that same image in bounded
  worker turns. Keep scratch and frames out of the queue's eight inline
  work slots.
- **Own the staging.** Reserve the world's budget before taking frames.
  A staging owner must explicitly drain child frames on cancellation,
  read failure, close and world teardown. Publish the handle only after
  every frame is initialized. Neither EPT nor a vCPU belongs in this step.

Format references: [Linux/x86 Boot Protocol](https://docs.kernel.org/arch/x86/boot.html)
and [Zero Page](https://docs.kernel.org/arch/x86/zero-page.html).
