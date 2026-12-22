use core::arch::asm;
use core::mem::offset_of;

use super::super::interrupt::KPTI_VERW_SELECTOR;
use super::field;

pub(super) fn cr0() -> u64 {
    let value: u64;
    // SAFETY: reading a control register in ring 0 has no side effect.
    unsafe {
        asm!("mov {value}, cr0", value = out(reg) value, options(nomem, nostack, preserves_flags));
    };
    value
}

pub(super) fn cr4() -> u64 {
    let value: u64;
    // SAFETY: reading a control register in ring 0 has no side effect.
    unsafe {
        asm!("mov {value}, cr4", value = out(reg) value, options(nomem, nostack, preserves_flags));
    };
    value
}

/// # Safety
///
/// `value` must be what `cr4` read on this processor, with only `VMXE` changed, and `VMXE` may
/// clear only outside VMX operation.
pub(super) unsafe fn write_cr4(value: u64) {
    // SAFETY: the caller changes only `VMXE`, where the processor admits it.
    unsafe { asm!("mov cr4, {value}", value = in(reg) value, options(nostack, preserves_flags)) };
}

fn write_cr2(value: u64) {
    // SAFETY: CR2 only reports the last page fault, whose handler read it before this thread ran.
    unsafe {
        asm!("mov cr2, {value}", value = in(reg) value, options(nomem, nostack, preserves_flags));
    };
}

fn cr2() -> u64 {
    let value: u64;
    // SAFETY: reading a control register in ring 0 has no side effect.
    unsafe {
        asm!("mov {value}, cr2", value = out(reg) value, options(nomem, nostack, preserves_flags));
    };
    value
}

/// # Safety
///
/// `CR4.VMXE` must be set with interrupts off, and `region` must be a frame that holds the
/// enumerated revision and stays the processor's alone until `vmxoff`.
pub(super) unsafe fn vmxon(region: u64) {
    let failed: u8;
    // SAFETY: the caller hands over a prepared region under the enabling control bit.
    unsafe {
        asm!(
            "vmxon [{pointer}]",
            "setbe {failed}",
            pointer = in(reg) &raw const region,
            failed = lateout(reg_byte) failed,
            options(nostack),
        );
    }
    assert!(failed == 0, "VMXON refused a prepared region");
}

/// # Safety
///
/// This processor must be in VMX root operation with no control structure active on it.
pub(super) unsafe fn vmxoff() {
    // SAFETY: the caller leaves root operation it entered on this processor.
    unsafe { asm!("vmxoff", options(nostack)) };
}

/// # Safety
///
/// This processor must be in VMX root operation, and `structure` must be a frame that holds the
/// enumerated revision and is active on no other processor.
pub(super) unsafe fn vmclear(structure: u64) {
    let failed: u8;
    // SAFETY: the caller owns the structure and the processor is in root operation.
    unsafe {
        asm!(
            "vmclear [{pointer}]",
            "setbe {failed}",
            pointer = in(reg) &raw const structure,
            failed = lateout(reg_byte) failed,
            options(nostack),
        );
    }
    assert!(failed == 0, "VMCLEAR refused a control structure");
}

/// # Safety
///
/// As for `vmclear`, and the structure must have been cleared since it was last active; it stays
/// the processor's alone until the next `vmclear`.
pub(super) unsafe fn vmptrld(structure: u64) {
    let failed: u8;
    // SAFETY: the caller owns a cleared structure and the processor is in root operation.
    unsafe {
        asm!(
            "vmptrld [{pointer}]",
            "setbe {failed}",
            pointer = in(reg) &raw const structure,
            failed = lateout(reg_byte) failed,
            options(nostack),
        );
    }
    assert!(failed == 0, "VMPTRLD refused a control structure");
}

// Proof that a control structure is current on this processor, held by the interval that loaded it.
#[derive(Debug)]
pub(super) struct Current(());

impl Current {
    /// # Safety
    ///
    /// A control structure must be current on this processor, with interrupts off, for as long as
    /// the result lives, and no other `Current` may exist here.
    pub(super) const unsafe fn assume() -> Self {
        Self(())
    }

    #[expect(
        clippy::unused_self,
        reason = "the value proves a control structure is current"
    )]
    pub(super) fn read(&self, at: u64) -> u64 {
        let value: u64;
        let failed: u8;
        // SAFETY: a control structure is current, and a read of an undefined field only fails.
        unsafe {
            asm!(
                "vmread {value}, {field}",
                "setbe {failed}",
                value = lateout(reg) value,
                field = in(reg) at,
                failed = lateout(reg_byte) failed,
                options(nostack),
            );
        }
        assert!(failed == 0, "VMREAD refused field {at:#x}");
        value
    }

    /// # Safety
    ///
    /// The host fields must describe this processor's live state, and every address, list and
    /// control must keep what the guest can reach to its own nested pages.
    #[expect(
        clippy::unused_self,
        reason = "the value proves a control structure is current"
    )]
    pub(super) unsafe fn write(&mut self, at: u64, value: u64) {
        let failed: u8;
        // SAFETY: a control structure is current and the caller vouches for the field's value.
        unsafe {
            asm!(
                "vmwrite {field}, {value}",
                "setbe {failed}",
                value = in(reg) value,
                field = in(reg) at,
                failed = lateout(reg_byte) failed,
                options(nostack),
            );
        }
        assert!(failed == 0, "VMWRITE refused field {at:#x}");
    }

    #[expect(
        clippy::unused_self,
        reason = "the value proves a control structure is current"
    )]
    // Drops every translation this processor derived from the nested tables `pointer` names.
    pub(super) fn invalidate(&self, pointer: u64) {
        let descriptor = [pointer, 0u64];
        let failed: u8;
        // SAFETY: single-context invalidation was enumerated, and it only drops cached entries.
        unsafe {
            asm!(
                "invept {kind}, [{descriptor}]",
                "setbe {failed}",
                kind = in(reg) 1u64,
                descriptor = in(reg) &raw const descriptor,
                failed = lateout(reg_byte) failed,
                options(nostack),
            );
        }
        assert!(failed == 0, "INVEPT refused a nested pointer");
    }

    // Runs the guest until its next exit; a refused entry reports the instruction error.
    /// # Safety
    ///
    /// Every field of the current structure must have been written: guest state the processor
    /// checks itself, controls that exit on whatever the guest must not reach, and host fields
    /// for this processor and address space. The guest's extended state must be loaded.
    pub(super) unsafe fn enter(
        &mut self,
        registers: &mut Registers,
        launched: bool,
    ) -> Result<(), u64> {
        write_cr2(registers.faulting);
        let failed: u64;
        // SAFETY: the caller prepared the structure. The exit resumes at `2` on this stack, whose
        // top still holds the register file, and every callee-saved register is popped back.
        unsafe {
            asm!(
                "push rbx",
                "push rbp",
                "push rdi",
                "cmp [rdi + {stack}], rsp",
                "je 6f",
                "mov [rdi + {stack}], rsp",
                "mov eax, {host_rsp}",
                "vmwrite rax, rsp",
                "lea rcx, [rip + 2f]",
                "mov eax, {host_rip}",
                "vmwrite rax, rcx",
                "6:",
                "verw word ptr [rip + {selector}]",
                "test sil, sil",
                "mov rax, [rdi]",
                "mov rcx, [rdi + 8]",
                "mov rdx, [rdi + 16]",
                "mov rbx, [rdi + 24]",
                "mov rbp, [rdi + 40]",
                "mov rsi, [rdi + 48]",
                "mov r8, [rdi + 64]",
                "mov r9, [rdi + 72]",
                "mov r10, [rdi + 80]",
                "mov r11, [rdi + 88]",
                "mov r12, [rdi + 96]",
                "mov r13, [rdi + 104]",
                "mov r14, [rdi + 112]",
                "mov r15, [rdi + 120]",
                "mov rdi, [rdi + 56]",
                "jnz 5f",
                "vmlaunch",
                "jmp 3f",
                "5:",
                "vmresume",
                "3:",
                "pop rdi",
                "mov eax, 1",
                "jmp 4f",
                "2:",
                "push rdi",
                "mov rdi, [rsp + 8]",
                "mov [rdi], rax",
                "mov [rdi + 8], rcx",
                "mov [rdi + 16], rdx",
                "mov [rdi + 24], rbx",
                "mov [rdi + 40], rbp",
                "mov [rdi + 48], rsi",
                "pop qword ptr [rdi + 56]",
                "mov [rdi + 64], r8",
                "mov [rdi + 72], r9",
                "mov [rdi + 80], r10",
                "mov [rdi + 88], r11",
                "mov [rdi + 96], r12",
                "mov [rdi + 104], r13",
                "mov [rdi + 112], r14",
                "mov [rdi + 120], r15",
                "pop rdi",
                "xor eax, eax",
                "4:",
                "pop rbp",
                "pop rbx",
                stack = const offset_of!(Registers, host_stack),
                host_rsp = const field::HOST_RSP,
                host_rip = const field::HOST_RIP,
                selector = sym KPTI_VERW_SELECTOR,
                inout("rdi") registers as *mut Registers => _,
                inout("rsi") u64::from(launched) => _,
                lateout("rax") failed,
                lateout("rcx") _,
                lateout("rdx") _,
                lateout("r8") _,
                lateout("r9") _,
                lateout("r10") _,
                lateout("r11") _,
                lateout("r12") _,
                lateout("r13") _,
                lateout("r14") _,
                lateout("r15") _,
            );
        }
        registers.faulting = cr2();
        if failed == 0 {
            Ok(())
        } else {
            Err(self.read(field::INSTRUCTION_ERROR))
        }
    }
}

// The guest's general registers in the processor's numbering; the control structure holds the
// stack pointer, so its slot here is unused.
#[derive(Clone, Copy, Debug)]
#[repr(C)]
pub(super) struct Registers {
    pub(super) general: [u64; 16],
    faulting: u64,
    // The host stack pointer the control structure names, zero when it names none.
    pub(super) host_stack: u64,
}

impl Registers {
    pub(super) const EMPTY: Self = Self {
        general: [0; 16],
        faulting: 0,
        host_stack: 0,
    };
}
