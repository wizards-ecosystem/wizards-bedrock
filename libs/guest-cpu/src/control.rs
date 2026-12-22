pub const CR0_PE: u64 = 1 << 0;
const CR0_MP: u64 = 1 << 1;
const CR0_EM: u64 = 1 << 2;
const CR0_TS: u64 = 1 << 3;
const CR0_ET: u64 = 1 << 4;
const CR0_NE: u64 = 1 << 5;
const CR0_WP: u64 = 1 << 16;
const CR0_AM: u64 = 1 << 18;
const CR0_NW: u64 = 1 << 29;
const CR0_CD: u64 = 1 << 30;
pub const CR0_PG: u64 = 1 << 31;

const CR4_PAE: u64 = 1 << 5;
const CR4_MCE: u64 = 1 << 6;
const CR4_VMXE: u64 = 1 << 13;

const CR4_VME: u64 = 1 << 0;
const CR4_PVI: u64 = 1 << 1;
const CR4_TSD: u64 = 1 << 2;
const CR4_DE: u64 = 1 << 3;
const CR4_PSE: u64 = 1 << 4;
const CR4_PGE: u64 = 1 << 7;
const CR4_PCE: u64 = 1 << 8;
const CR4_OSFXSR: u64 = 1 << 9;
const CR4_OSXMMEXCPT: u64 = 1 << 10;
const CR4_UMIP: u64 = 1 << 11;
const CR4_FSGSBASE: u64 = 1 << 16;
const CR4_SMEP: u64 = 1 << 20;
const CR4_SMAP: u64 = 1 << 21;

const EFER_SCE: u64 = 1 << 0;
const EFER_LME: u64 = 1 << 8;
const EFER_LMA: u64 = 1 << 10;
const EFER_NXE: u64 = 1 << 11;

pub const START_CR0: u64 = CR0_PE | CR0_ET | CR0_PG;
pub const START_CR4: u64 = CR4_PAE;
pub const START_EFER: u64 = EFER_LME | EFER_LMA;

// Bits the guest reads and writes with no exit; every other bit of the register is the host's.
pub const CR0_GUEST: u64 = CR0_MP | CR0_EM | CR0_TS | CR0_WP | CR0_AM;
pub const CR4_GUEST: u64 = CR4_VME
    | CR4_PVI
    | CR4_TSD
    | CR4_DE
    | CR4_PSE
    | CR4_PGE
    | CR4_PCE
    | CR4_OSFXSR
    | CR4_OSXMMEXCPT
    | CR4_UMIP
    | CR4_FSGSBASE
    | CR4_SMEP
    | CR4_SMAP;

const CR0_DEFINED: u64 = CR0_PE
    | CR0_MP
    | CR0_EM
    | CR0_TS
    | CR0_ET
    | CR0_NE
    | CR0_WP
    | CR0_AM
    | CR0_NW
    | CR0_CD
    | CR0_PG;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cr0Write {
    // What the processor holds, and what the guest reads back for the host's bits.
    Accept { real: u64, shadow: u64 },
    Fault,
    LeavesLongMode,
}

pub const fn write_cr0(value: u64) -> Cr0Write {
    if value & !CR0_DEFINED != 0
        || value & (CR0_CD | CR0_NW) == CR0_NW
        || value & (CR0_PE | CR0_PG) == CR0_PG
    {
        return Cr0Write::Fault;
    }
    if value & (CR0_PE | CR0_PG) != CR0_PE | CR0_PG {
        return Cr0Write::LeavesLongMode;
    }
    Cr0Write::Accept {
        real: real_cr0(value),
        shadow: value | CR0_ET,
    }
}

// Caching stays on whatever the guest asks: its memory is write-back by its nested entries.
pub const fn real_cr0(value: u64) -> u64 {
    value & CR0_GUEST | CR0_PE | CR0_ET | CR0_NE | CR0_PG
}

pub const fn real_cr4(value: u64) -> u64 {
    value & CR4_GUEST | CR4_PAE | CR4_MCE | CR4_VMXE
}

// The guest never leaves long mode, so its enable and active bits keep their value.
#[must_use = "`None` is a general protection fault"]
pub const fn write_efer(value: u64) -> Option<u64> {
    const KEPT: u64 = EFER_LME | EFER_LMA;
    if value & !(EFER_SCE | EFER_NXE | KEPT) != 0 || value & EFER_LME == 0 {
        return None;
    }
    Some(value | KEPT)
}
