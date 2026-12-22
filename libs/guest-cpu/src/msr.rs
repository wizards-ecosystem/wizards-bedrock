#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

#[cfg(verus_only)]
use crate::proof;

// The syscall registers and the processor number, which the processor reads itself and only an
// intercepted write changes, in the order a guest's register list keeps them.
#[verus_verify]
pub const LISTED: [u32; 5] = [
    0xc000_0081,
    0xc000_0082,
    0xc000_0083,
    0xc000_0084,
    0xc000_0103,
];
#[verus_verify]
pub const KERNEL_GS_BASE: u32 = 0xc000_0102;

#[verus_verify]
const COUNTER: u32 = 0x10;
#[verus_verify]
const PLATFORM: u32 = 0x17;
#[verus_verify]
const MICROCODE: u32 = 0x8b;
#[verus_verify]
const SPECULATION: u32 = 0x10a;
#[verus_verify]
const MISCELLANEOUS: u32 = 0x1a0;
#[verus_verify]
const DEBUG_CONTROL: u32 = 0x1d9;
#[verus_verify]
const PAGE_ATTRIBUTES: u32 = 0x277;
#[verus_verify]
const EFER: u32 = 0xc000_0080;

// Fast string operation, with branch trace and precise event sampling unavailable.
#[verus_verify]
const MISCELLANEOUS_VALUE: u64 = 1 << 0 | 1 << 11 | 1 << 12;
#[verus_verify]
pub const START_PAGE_ATTRIBUTES: u64 = 0x0007_0406_0007_0406;

// RDCL_NO, SKIP_L1DFL_VMENTRY, SSB_NO, MDS_NO, IF_PSCHANGE_MC_NO, TAA_NO, SBDR_SSDP_NO, FBSDP_NO,
// PSDP_NO, BHI_NO, PBRSB_NO, GDS_NO, RFDS_NO.
#[verus_verify]
const IMMUNITIES: u64 = 1 << 0
    | 1 << 3
    | 1 << 4
    | 1 << 5
    | 1 << 6
    | 1 << 8
    | 1 << 13
    | 1 << 14
    | 1 << 15
    | 1 << 20
    | 1 << 24
    | 1 << 26
    | 1 << 27;

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Read {
    Value(u64),
    Counter,
    Efer,
    PageAttributes,
    Fault,
}

#[verus_spec(r => ensures
    match r {
        Read::Value(_) => index == 0x17 || index == 0x8b || index == 0x10a || index == 0x1a0
            || index == 0x1d9,
        Read::Counter => index == 0x10,
        Read::Efer => index == 0xc000_0080,
        Read::PageAttributes => index == 0x277,
        Read::Fault => true,
    },
    r matches Read::Value(value) ==> value == 0 || value == 0x1801
        || (speculation matches Some(bits) && value == bits & 0x0d10_e179),
)]
pub const fn read(index: u32, speculation: Option<u64>) -> Read {
    proof! {
        assert(MISCELLANEOUS_VALUE == 0x1801) by (compute_only);
        assert(IMMUNITIES == 0x0d10_e179) by (compute_only);
    }
    match index {
        COUNTER => Read::Counter,
        PLATFORM | MICROCODE | DEBUG_CONTROL => Read::Value(0),
        SPECULATION => match speculation {
            Some(bits) => Read::Value(bits & IMMUNITIES),
            None => Read::Fault,
        },
        MISCELLANEOUS => Read::Value(MISCELLANEOUS_VALUE),
        PAGE_ATTRIBUTES => Read::PageAttributes,
        EFER => Read::Efer,
        _ => Read::Fault,
    }
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Write {
    Ignore,
    Efer(u64),
    PageAttributes(u64),
    Listed(usize, u64),
    Fault,
}

#[verus_spec(r => ensures
    match r {
        Write::Fault => true,
        Write::Ignore => index == 0x1a0 || (index == 0x8b || index == 0x1d9) && value == 0,
        Write::Efer(kept) => index == 0xc000_0080 && proof::enterable_efer(kept),
        Write::PageAttributes(kept) => index == 0x277 && kept == value
            && proof::page_attributes(kept),
        Write::Listed(at, kept) => at < LISTED.len() && LISTED[at as int] == index
            && proof::loadable(index, kept),
    },
)]
pub const fn write(index: u32, value: u64) -> Write {
    proof! {
        proof::lemma_high_half(value);
    }
    match index {
        MICROCODE | DEBUG_CONTROL => {
            if value == 0 {
                Write::Ignore
            } else {
                Write::Fault
            }
        }
        MISCELLANEOUS => Write::Ignore,
        PAGE_ATTRIBUTES if attributes_are_valid(value) => Write::PageAttributes(value),
        EFER => match super::control::write_efer(value) {
            Some(value) => Write::Efer(value),
            None => Write::Fault,
        },
        0xc000_0081 => Write::Listed(0, value),
        0xc000_0082 if is_canonical(value) => Write::Listed(1, value),
        0xc000_0083 if is_canonical(value) => Write::Listed(2, value),
        0xc000_0084 if value >> 32 == 0 => Write::Listed(3, value),
        0xc000_0103 if value >> 32 == 0 => Write::Listed(4, value),
        _ => Write::Fault,
    }
}

verus! {

const fn attributes_are_valid(value: u64) -> (r: bool)
    ensures
        r == proof::page_attributes(value),
{
    let mut at = 0u64;
    while at < 8
        invariant
            at <= 8,
            forall|before: u64| before < at ==> proof::memory_type(#[trigger] proof::byte(value, before)),
        decreases 8 - at,
    {
        if !matches!(value >> (8 * at) & 0xff, 0 | 1 | 4..=7) {
            assert(!proof::memory_type(proof::byte(value, at)));
            return false;
        }
        at += 1;
    }
    true
}

}

#[verus_spec(r => ensures r == proof::canonical(value))]
pub const fn is_canonical(value: u64) -> bool {
    let top = value >> 47;
    top == 0 || top == 0x1_ffff
}

// SYSENTER and segment base registers live in the control structure, and the processor loads the
// listed ones for the guest, so these never exit.
#[verus_verify]
const DIRECT: [u32; 6] = [
    0x174,
    0x175,
    0x176,
    0xc000_0100,
    0xc000_0101,
    KERNEL_GS_BASE,
];

verus! {

// One eight-byte word of the interception bitmap: reads of low then high registers, then writes.
pub const fn bitmap_word(word: usize) -> (r: u64)
    requires
        word < 512,
    ensures
        forall|bit: u64| bit < 64 ==> #[trigger] proof::bit_set(r, bit)
            == !proof::passes(proof::register(word, bit), word >= 256),
{
    let mut intercepted = u64::MAX;
    proof {
        proof::lemma_all_set();
    }
    let mut at = 0;
    while at < DIRECT.len()
        invariant
            word < 512,
            at <= DIRECT.len(),
            forall|bit: u64| bit < 64 ==> #[trigger] proof::bit_set(intercepted, bit)
                == !proof::among(DIRECT@, at as int, proof::register(word, bit)),
        decreases DIRECT.len() - at,
    {
        let (reads, writes) = (passing(word, DIRECT[at], false), passing(word, DIRECT[at], true));
        proof {
            proof::lemma_and(intercepted, reads);
            proof::lemma_and(intercepted & reads, writes);
        }
        intercepted = intercepted & reads & writes;
        at += 1;
    }
    at = 0;
    while at < LISTED.len()
        invariant
            word < 512,
            at <= LISTED.len(),
            forall|bit: u64| bit < 64 ==> #[trigger] proof::bit_set(intercepted, bit)
                == !(proof::among(DIRECT@, DIRECT.len() as int, proof::register(word, bit))
                || word < 256 && proof::among(LISTED@, at as int, proof::register(word, bit))),
        decreases LISTED.len() - at,
    {
        let reads = passing(word, LISTED[at], false);
        proof {
            proof::lemma_and(intercepted, reads);
        }
        intercepted = intercepted & reads;
        at += 1;
    }
    intercepted
}

// Clears the bit for one register where `word` holds it.
const fn passing(word: usize, index: u32, writes: bool) -> (r: u64)
    requires
        word < 512,
        index < 0x2000 || 0xc000_0000 <= index < 0xc000_2000,
    ensures
        forall|bit: u64| bit < 64 ==> #[trigger] proof::bit_set(r, bit)
            == !(proof::register(word, bit) == index && writes == (word >= 256)),
{
    let half: usize = if index >= 0xc000_0000 { 128 } else { 0 };
    let access: usize = if writes { 256 } else { 0 };
    let at = index & 0x1fff;
    proof {
        proof::lemma_all_set();
        proof::lemma_register(index);
        proof::lemma_all_but((at % 64) as u64);
    }
    if access + half + (at / 64) as usize == word {
        !(1 << (at % 64) as u64)
    } else {
        u64::MAX
    }
}

}
