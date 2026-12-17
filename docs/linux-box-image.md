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

These are guest addresses. The command does not authenticate the image,
write guest memory, set up a virtual CPU, or boot Linux. A loader must
place the pages and descriptor bytes, identity-map the boot data and the
kernel’s full initialization range, and apply the entry state to a 64-bit CPU. It must keep its own page tables
and stack clear of the staged regions.

Format references: [Linux/x86 Boot Protocol](https://docs.kernel.org/arch/x86/boot.html)
and [Zero Page](https://docs.kernel.org/arch/x86/zero-page.html).
