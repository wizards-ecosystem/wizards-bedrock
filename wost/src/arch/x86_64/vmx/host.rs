use core::arch::asm;
use core::arch::x86_64::__cpuid_count;

use guest_cpu::control;

use super::super::table::TablePointer;
use super::super::{cpu, interrupt, msr, segment, xstate};
use super::instruction::{Current, cr0, cr4, vmclear, vmptrld, vmxoff, vmxon, write_cr4};
use super::{Refusal, field};
use crate::mm::pool::ArenaFrame;

const FEATURE_CONTROL: u32 = 0x3a;
const BASIC: u32 = 0x480;
const MISCELLANEOUS: u32 = 0x485;
const CR0_FIXED0: u32 = 0x486;
const CR0_FIXED1: u32 = 0x487;
const CR4_FIXED0: u32 = 0x488;
const CR4_FIXED1: u32 = 0x489;
const SECONDARY: u32 = 0x48b;
const NESTED_CAPABILITIES: u32 = 0x48c;
const TRUE_PIN: u32 = 0x48d;
const TRUE_PRIMARY: u32 = 0x48e;
const TRUE_EXIT: u32 = 0x48f;
const TRUE_ENTRY: u32 = 0x490;
const EFER: u32 = 0xc000_0080;
const FS_BASE: u32 = 0xc000_0100;
const GS_BASE: u32 = 0xc000_0101;
const SYSENTER_CS: u32 = 0x174;
const SYSENTER_ESP: u32 = 0x175;
const SYSENTER_EIP: u32 = 0x176;
const VMXE: u64 = 1 << 13;

const EXTERNAL_INTERRUPTS: u32 = 1 << 0;
const NON_MASKABLE_INTERRUPTS: u32 = 1 << 3;
const PREEMPTION_TIMER: u32 = 1 << 6;

pub(super) const INTERRUPT_WINDOW: u32 = 1 << 2;
pub(super) const OFFSET_COUNTER: u32 = 1 << 3;
pub(super) const COUNTER_READS: u32 = 1 << 12;
const HALT: u32 = 1 << 7;
const MWAIT: u32 = 1 << 10;
const PERFORMANCE_READS: u32 = 1 << 11;
const TASK_PRIORITY: u32 = 1 << 19 | 1 << 20;
const DEBUG_REGISTERS: u32 = 1 << 23;
const EVERY_PORT: u32 = 1 << 24;
const USE_MSR_BITMAP: u32 = 1 << 28;
const MONITOR: u32 = 1 << 29;
const SECONDARY_ACTIVE: u32 = 1 << 31;

const NESTED_PAGES: u32 = 1 << 1;
const COUNTER_AND_PROCESSOR: u32 = 1 << 3;
const CACHE_WRITEBACK: u32 = 1 << 6;
const RANDOM: u32 = 1 << 11;
const SEED: u32 = 1 << 16;

const LONG_MODE: u32 = 1 << 9;
const EXIT_LOADS_EFER: u32 = 1 << 21;
const ENTRY_LOADS_DEBUG: u32 = 1 << 2;
const ENTRY_LOADS_EFER: u32 = 1 << 15;

// Reserved controls that read as one on every processor, and the saves of guest state.
const PIN_DEFAULTS: u32 = 0x0000_0016;
const PRIMARY_DEFAULTS: u32 = 0x0400_6172;
const EXIT_DEFAULTS: u32 = 0x0003_6dff;
const ENTRY_DEFAULTS: u32 = 0x0000_11ff;

#[derive(Clone, Copy, Debug)]
pub(super) struct Capabilities {
    pub(super) revision: u32,
    pub(super) pin: u32,
    pub(super) primary: u32,
    pub(super) secondary: u32,
    pub(super) exit: u32,
    pub(super) entry: u32,
    // The preemption timer counts once per this many bits of the counter.
    pub(super) timer_shift: u32,
    pub(super) speculation: Option<u64>,
}

impl Capabilities {
    pub(super) fn read() -> Result<Self, Refusal> {
        const VMX: u32 = 1 << 5;
        const RDTSCP: u32 = 1 << 27;
        // Four-level walks, write-back walks, INVEPT and its single-context form.
        const NESTED: u64 = 1 << 6 | 1 << 14 | 1 << 20 | 1 << 25;
        if __cpuid_count(1, 0).ecx & VMX == 0 {
            return Err(Refusal::Unsupported("hardware virtualisation"));
        }
        if __cpuid_count(0x8000_0001, 0).edx & RDTSCP == 0 {
            return Err(Refusal::Unsupported("RDTSCP"));
        }
        if msr::read(FEATURE_CONTROL) & 5 != 5 {
            return Err(Refusal::Unsupported("VMX enabled by its firmware"));
        }
        if !xstate::user_state_is_isolated() {
            return Err(Refusal::Unsupported("managed extended state"));
        }
        let speculation = cpu::speculation_posture();
        if !speculation.guests_cannot_sample_l1() {
            return Err(Refusal::Unsupported("L1 data cache immune to a guest"));
        }
        if !speculation.guests_cannot_steer_branches() {
            return Err(Refusal::Unsupported("branch prediction immune to a guest"));
        }
        let basic = msr::read(BASIC);
        let revision = basic as u32;
        let bytes = (basic >> 32) & 0x1fff;
        if revision & 1 << 31 != 0 || bytes == 0 || bytes > 4096 || basic >> 50 & 0xf != 6 {
            return Err(Refusal::Unsupported("write-back VMX regions of one page"));
        }
        if basic & 1 << 48 != 0 || basic & 1 << 55 == 0 {
            return Err(Refusal::Unsupported("guest CR3 loads without an exit"));
        }
        fixed_bits_hold(cr0(), cr4() | VMXE)?;
        fixed_bits_hold(
            control::real_cr0(control::START_CR0),
            control::real_cr4(control::START_CR4),
        )?;
        let pin = controls(
            TRUE_PIN,
            EXTERNAL_INTERRUPTS | NON_MASKABLE_INTERRUPTS | PREEMPTION_TIMER,
            0,
            PIN_DEFAULTS,
        )?;
        let primary = controls(
            TRUE_PRIMARY,
            HALT | MWAIT
                | PERFORMANCE_READS
                | TASK_PRIORITY
                | DEBUG_REGISTERS
                | EVERY_PORT
                | USE_MSR_BITMAP
                | MONITOR
                | SECONDARY_ACTIVE,
            0,
            PRIMARY_DEFAULTS,
        )?;
        let changing = INTERRUPT_WINDOW | OFFSET_COUNTER | COUNTER_READS;
        if (msr::read(TRUE_PRIMARY) >> 32) as u32 & changing != changing {
            return Err(Refusal::Unsupported("counter and window controls"));
        }
        let secondary = controls(
            SECONDARY,
            NESTED_PAGES | COUNTER_AND_PROCESSOR,
            CACHE_WRITEBACK | RANDOM | SEED,
            0,
        )?;
        if msr::read(NESTED_CAPABILITIES) & NESTED != NESTED {
            return Err(Refusal::Unsupported("four-level write-back nested pages"));
        }
        Ok(Self {
            revision,
            pin,
            primary,
            secondary,
            exit: controls(TRUE_EXIT, LONG_MODE | EXIT_LOADS_EFER, 0, EXIT_DEFAULTS)?,
            entry: controls(
                TRUE_ENTRY,
                LONG_MODE | ENTRY_LOADS_DEBUG | ENTRY_LOADS_EFER,
                0,
                ENTRY_DEFAULTS,
            )?,
            timer_shift: msr::read(MISCELLANEOUS) as u32 & 0x1f,
            speculation: speculation.capabilities(),
        })
    }
}

fn fixed_bits_hold(cr0: u64, cr4: u64) -> Result<(), Refusal> {
    let holds = |value: u64, set: u32, allowed: u32| {
        let set = msr::read(set);
        value & set == set && value & !msr::read(allowed) == 0
    };
    (holds(cr0, CR0_FIXED0, CR0_FIXED1) && holds(cr4, CR4_FIXED0, CR4_FIXED1))
        .then_some(())
        .ok_or(Refusal::Unsupported("the control registers VMX fixes"))
}

fn controls(index: u32, needed: u32, wanted: u32, defaults: u32) -> Result<u32, Refusal> {
    let allowed = msr::read(index);
    let mandatory = allowed as u32;
    let permitted = (allowed >> 32) as u32;
    if needed & !permitted != 0 || mandatory & !(needed | wanted | defaults) != 0 {
        return Err(Refusal::Unsupported(
            "the virtualisation controls a guest needs",
        ));
    }
    Ok(needed | wanted & permitted | mandatory)
}

const HOST_FIELDS: usize = 19;

// What the control structure last named as host state, so an interval writes only what differs.
#[derive(Clone, Copy, Debug)]
pub(super) struct HostState([u64; HOST_FIELDS]);

impl HostState {
    // The reserved selectors make every field differ from a first reading.
    pub(super) const UNKNOWN: Self = Self([u64::MAX; HOST_FIELDS]);

    pub(super) fn load(&mut self, root: &mut Root) {
        let tables = root.tables;
        let [es, cs, ss, ds, fs, gs, tr] = field::HOST_SELECTORS;
        let state = [
            (es, 0),
            (cs, u64::from(tables.cs)),
            (ss, u64::from(tables.ss)),
            (ds, 0),
            (fs, 0),
            (gs, 0),
            (tr, u64::from(tables.tr)),
            (field::HOST_EFER, msr::read(EFER)),
            (field::HOST_SYSENTER_CS, msr::read(SYSENTER_CS)),
            (field::HOST_CR0, cr0()),
            (field::HOST_CR3, cpu::page_table_register()),
            (field::HOST_CR4, root.cr4 | VMXE),
            (field::HOST_FS_BASE, msr::read(FS_BASE)),
            (field::HOST_GS_BASE, msr::read(GS_BASE)),
            (field::HOST_TR_BASE, segment::current_task_state_base()),
            (field::HOST_GDTR_BASE, tables.gdt.base()),
            (field::HOST_IDTR_BASE, tables.idt.base()),
            (field::HOST_SYSENTER_ESP, msr::read(SYSENTER_ESP)),
            (field::HOST_SYSENTER_EIP, msr::read(SYSENTER_EIP)),
        ];
        for (known, (at, value)) in self.0.iter_mut().zip(state) {
            if *known != value {
                // SAFETY: the value was just read from this processor, which stays here with
                // interrupts off for as long as the structure is current.
                unsafe { root.current.write(at, value) };
                *known = value;
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Tables {
    gdt: TablePointer,
    idt: TablePointer,
    cs: u16,
    ss: u16,
    ds: u16,
    es: u16,
    tr: u16,
}

impl Tables {
    fn read() -> Self {
        let mut gdt = TablePointer::empty();
        let mut idt = TablePointer::empty();
        let (cs, ss, ds, es, tr): (u16, u16, u16, u16, u16);
        // SAFETY: these instructions only read this processor's live tables and selectors.
        unsafe {
            asm!(
                "sgdt [{gdt}]",
                "sidt [{idt}]",
                "mov {cs:x}, cs",
                "mov {ss:x}, ss",
                "mov {ds:x}, ds",
                "mov {es:x}, es",
                "str {tr:x}",
                gdt = in(reg) &raw mut gdt,
                idt = in(reg) &raw mut idt,
                cs = out(reg) cs,
                ss = out(reg) ss,
                ds = out(reg) ds,
                es = out(reg) es,
                tr = out(reg) tr,
                options(nostack),
            );
        }
        assert!(
            (cs | ss | tr) & 7 == 0,
            "a guest exit cannot restore this processor's selectors"
        );
        Self {
            gdt,
            idt,
            cs,
            ss,
            ds,
            es,
            tr,
        }
    }

    // A guest exit loads both table limits as 0xffff and nulls the data selectors. Ring 3 may have
    // left `fs` or `gs` named; it gets both back null over the bases it had, as after a switch.
    fn restore(&self) {
        // SAFETY: both pointers and both selectors were read from this processor before the guest
        // ran, interrupts have stayed off since, and the tables they name are never freed.
        unsafe {
            asm!(
                "lgdt [{gdt}]",
                "lidt [{idt}]",
                "mov ds, {ds:x}",
                "mov es, {es:x}",
                gdt = in(reg) &raw const self.gdt,
                idt = in(reg) &raw const self.idt,
                ds = in(reg) self.ds,
                es = in(reg) self.es,
                options(nostack, preserves_flags),
            );
        }
    }
}

// This processor in VMX root operation with one guest's control structure current; interrupts
// stay off until the drop leaves both.
#[derive(Debug)]
pub(super) struct Root {
    pub(super) current: Current,
    cr4: u64,
    structure: u64,
    tables: Tables,
}

impl Root {
    /// # Safety
    ///
    /// Both frames must hold the revision `Capabilities` read, belong to one guest, and be used by
    /// no other processor until the result drops. `fresh` says the structure was never cleared.
    pub(super) unsafe fn enter(region: &ArenaFrame, structure: &ArenaFrame, fresh: bool) -> Self {
        assert!(
            !interrupt::are_enabled(),
            "VMX root operation excludes interrupts"
        );
        let tables = Tables::read();
        let cr4 = cr4();
        let structure = structure.address().get();
        // SAFETY: only `VMXE` changes, and `Capabilities` checked the bits it fixes.
        unsafe { write_cr4(cr4 | VMXE) };
        // SAFETY: the caller hands over a prepared region, and the enabling bit was just set.
        unsafe { vmxon(region.address().get()) };
        if fresh {
            // SAFETY: the processor is in root operation and the caller owns the structure.
            unsafe { vmclear(structure) };
        }
        // SAFETY: the structure was cleared just now or when the last interval dropped.
        unsafe { vmptrld(structure) };
        Self {
            // SAFETY: the structure was just loaded and stays current until this value drops,
            // with interrupts off throughout.
            current: unsafe { Current::assume() },
            cr4,
            structure,
            tables,
        }
    }
}

impl Drop for Root {
    fn drop(&mut self) {
        assert!(
            !interrupt::are_enabled(),
            "VMX root operation excludes interrupts"
        );
        // SAFETY: the structure is current here and in use nowhere else.
        unsafe { vmclear(self.structure) };
        // SAFETY: `enter` started root operation on this processor, which was not left since.
        unsafe { vmxoff() };
        // SAFETY: this is the value `enter` read, and root operation just ended.
        unsafe { write_cr4(self.cr4) };
        self.tables.restore();
    }
}
