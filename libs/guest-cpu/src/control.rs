#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

#[cfg(verus_only)]
use crate::proof;

#[verus_verify]
pub const CR0_PE: u64 = 1 << 0;
#[verus_verify]
pub const CR0_MP: u64 = 1 << 1;
#[verus_verify]
pub const CR0_EM: u64 = 1 << 2;
#[verus_verify]
pub const CR0_TS: u64 = 1 << 3;
#[verus_verify]
pub const CR0_ET: u64 = 1 << 4;
#[verus_verify]
pub const CR0_NE: u64 = 1 << 5;
#[verus_verify]
pub const CR0_WP: u64 = 1 << 16;
#[verus_verify]
pub const CR0_AM: u64 = 1 << 18;
#[verus_verify]
pub const CR0_NW: u64 = 1 << 29;
#[verus_verify]
pub const CR0_CD: u64 = 1 << 30;
#[verus_verify]
pub const CR0_PG: u64 = 1 << 31;

#[verus_verify]
pub const CR4_PAE: u64 = 1 << 5;
#[verus_verify]
pub const CR4_MCE: u64 = 1 << 6;
#[verus_verify]
pub const CR4_VMXE: u64 = 1 << 13;

#[verus_verify]
pub const CR4_VME: u64 = 1 << 0;
#[verus_verify]
pub const CR4_PVI: u64 = 1 << 1;
#[verus_verify]
pub const CR4_TSD: u64 = 1 << 2;
#[verus_verify]
pub const CR4_DE: u64 = 1 << 3;
#[verus_verify]
pub const CR4_PSE: u64 = 1 << 4;
#[verus_verify]
pub const CR4_PGE: u64 = 1 << 7;
#[verus_verify]
pub const CR4_PCE: u64 = 1 << 8;
#[verus_verify]
pub const CR4_OSFXSR: u64 = 1 << 9;
#[verus_verify]
pub const CR4_OSXMMEXCPT: u64 = 1 << 10;
#[verus_verify]
pub const CR4_UMIP: u64 = 1 << 11;
#[verus_verify]
pub const CR4_FSGSBASE: u64 = 1 << 16;
#[verus_verify]
pub const CR4_SMEP: u64 = 1 << 20;
#[verus_verify]
pub const CR4_SMAP: u64 = 1 << 21;

#[verus_verify]
pub const EFER_SCE: u64 = 1 << 0;
#[verus_verify]
pub const EFER_LME: u64 = 1 << 8;
#[verus_verify]
pub const EFER_LMA: u64 = 1 << 10;
#[verus_verify]
pub const EFER_NXE: u64 = 1 << 11;

#[verus_verify]
const EFER_KEPT: u64 = EFER_LME | EFER_LMA;

#[verus_verify]
pub const START_CR0: u64 = CR0_PE | CR0_ET | CR0_PG;
#[verus_verify]
pub const START_CR4: u64 = CR4_PAE;
#[verus_verify]
pub const START_EFER: u64 = EFER_LME | EFER_LMA;

// Bits the guest reads and writes with no exit; every other bit of the register is the host's.
#[verus_verify]
pub const CR0_GUEST: u64 = CR0_MP | CR0_EM | CR0_TS | CR0_WP | CR0_AM;
#[verus_verify]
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

#[verus_verify]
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

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Cr0Write {
    // What the processor holds, and what the guest reads back for the host's bits.
    Accept { real: u64, shadow: u64 },
    Fault,
    LeavesLongMode,
}

#[verus_spec(r => ensures
    r matches Cr0Write::Accept { real: held, shadow } ==> proof::enterable_cr0(held)
        && held & CR0_GUEST == value & CR0_GUEST,
)]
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
#[verus_spec(r => ensures proof::enterable_cr0(r), r & CR0_GUEST == value & CR0_GUEST)]
pub const fn real_cr0(value: u64) -> u64 {
    proof! {
        lemma_real_cr0(value);
    }
    value & CR0_GUEST | CR0_PE | CR0_ET | CR0_NE | CR0_PG
}

#[verus_spec(r => ensures proof::enterable_cr4(r), r & CR4_GUEST == value & CR4_GUEST)]
pub const fn real_cr4(value: u64) -> u64 {
    proof! {
        lemma_real_cr4(value);
    }
    value & CR4_GUEST | CR4_PAE | CR4_MCE | CR4_VMXE
}

// The guest never leaves long mode, so its enable and active bits keep their value.
#[verus_spec(r => ensures r matches Some(kept) ==> proof::enterable_efer(kept))]
#[must_use = "`None` is a general protection fault"]
pub const fn write_efer(value: u64) -> Option<u64> {
    proof! {
        lemma_efer(value);
    }
    if value & !(EFER_SCE | EFER_NXE | EFER_KEPT) != 0 || value & EFER_LME == 0 {
        return None;
    }
    Some(value | EFER_KEPT)
}

verus! {

proof fn lemma_guest_bits()
    ensures
        CR0_GUEST == 0x5_000e,
        CR4_GUEST == 0x31_0f9f,
        EFER_KEPT == 0x500,
        EFER_SCE | EFER_NXE | EFER_KEPT == 0xd01,
        CR0_PE == 1,
        CR0_ET == 0x10,
        CR0_NE == 0x20,
        CR0_PG == 0x8000_0000,
        CR4_PAE == 0x20,
        CR4_MCE == 0x40,
        CR4_VMXE == 0x2000,
{
    assert(CR0_GUEST == 0x5_000e) by (compute_only);
    assert(CR4_GUEST == 0x31_0f9f) by (compute_only);
    assert(EFER_KEPT == 0x500) by (compute_only);
    assert(EFER_SCE | EFER_NXE | EFER_KEPT == 0xd01) by (compute_only);
    assert(CR0_PE == 1 && CR0_ET == 0x10 && CR0_NE == 0x20 && CR0_PG == 0x8000_0000)
        by (compute_only);
    assert(CR4_PAE == 0x20 && CR4_MCE == 0x40 && CR4_VMXE == 0x2000) by (compute_only);
}

proof fn lemma_real_cr0(value: u64)
    ensures
        ({
            let held = (value & CR0_GUEST) | CR0_PE | CR0_ET | CR0_NE | CR0_PG;
            proof::enterable_cr0(held) && held & CR0_GUEST == value & CR0_GUEST
        }),
{
    lemma_guest_bits();
    assert({
        let held = (value & 0x5_000e) | 1 | 0x10 | 0x20 | 0x8000_0000;
        &&& held & 0x8000_0031 == 0x8000_0031
        &&& held & !0x8005_003f == 0
        &&& held & 0x5_000e == value & 0x5_000e
    }) by (bit_vector);
}

proof fn lemma_real_cr4(value: u64)
    ensures
        ({
            let held = (value & CR4_GUEST) | CR4_PAE | CR4_MCE | CR4_VMXE;
            proof::enterable_cr4(held) && held & CR4_GUEST == value & CR4_GUEST
        }),
{
    lemma_guest_bits();
    assert({
        let held = (value & 0x31_0f9f) | 0x20 | 0x40 | 0x2000;
        &&& held & 0x2060 == 0x2060
        &&& held & !0x31_2fff == 0
        &&& held & 0x31_0f9f == value & 0x31_0f9f
    }) by (bit_vector);
}

proof fn lemma_efer(value: u64)
    ensures
        value & !(EFER_SCE | EFER_NXE | EFER_KEPT) == 0 ==> proof::enterable_efer(value | EFER_KEPT),
{
    lemma_guest_bits();
    assert(value & !0xd01 == 0 ==> (value | 0x500) & 0x500 == 0x500 && (value | 0x500) & !0xd01 == 0)
        by (bit_vector);
}

}
