# Planning a Linux box image

Use an x86-64 relocatable Linux `bzImage` that supports boot protocol 2.12 or later.
For example, to plan the protected kernel in a 256 MiB guest:

```text
cargo xtask linux-image-plan path/to/bzImage 256
```

The command reads the setup header and prints three half-open ranges: bytes to
copy from the file, their destination in the guest, and the larger region the
kernel can use during initialization. It also prints the 64-bit entry address.
The file range excludes both the real-mode setup and any trailer outside the declared body.
This inspection does not authenticate the image, write guest memory, or boot it.

The host command assumes one contiguous RAM range from 1 MiB to the requested
limit, capped at 4 GiB. The `linux-boot` crate takes an explicit free range so
a loader can exclude its page tables, boot parameters, initrd and other
reservations. It keeps the kernel at or above its preferred address and honors
its published alignment. If either the code or initialization window does not
fit, there is no plan. A header whose initialization window is smaller than
the protected image is rejected, not silently enlarged.

Format reference: [Linux/x86 Boot Protocol](https://docs.kernel.org/arch/x86/boot.html).
