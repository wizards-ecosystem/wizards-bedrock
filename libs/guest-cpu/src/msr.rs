// The syscall registers and the processor number, which the processor reads itself and only an
// intercepted write changes, in the order a guest's register list keeps them.
pub const LISTED: [u32; 5] = [
    0xc000_0081,
    0xc000_0082,
    0xc000_0083,
    0xc000_0084,
    0xc000_0103,
];
pub const KERNEL_GS_BASE: u32 = 0xc000_0102;

const COUNTER: u32 = 0x10;
const PLATFORM: u32 = 0x17;
const MICROCODE: u32 = 0x8b;
const SPECULATION: u32 = 0x10a;
const MISCELLANEOUS: u32 = 0x1a0;
const DEBUG_CONTROL: u32 = 0x1d9;
const PAGE_ATTRIBUTES: u32 = 0x277;
const EFER: u32 = 0xc000_0080;

// Fast string operation, with branch trace and precise event sampling unavailable.
const MISCELLANEOUS_VALUE: u64 = 1 << 0 | 1 << 11 | 1 << 12;
pub const START_PAGE_ATTRIBUTES: u64 = 0x0007_0406_0007_0406;

// RDCL_NO, SKIP_L1DFL_VMENTRY, SSB_NO, MDS_NO, IF_PSCHANGE_MC_NO, TAA_NO, SBDR_SSDP_NO, FBSDP_NO,
// PSDP_NO, BHI_NO, PBRSB_NO, GDS_NO, RFDS_NO.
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Read {
    Value(u64),
    Counter,
    Efer,
    PageAttributes,
    Fault,
}

pub const fn read(index: u32, speculation: Option<u64>) -> Read {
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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Write {
    Ignore,
    Efer(u64),
    PageAttributes(u64),
    Listed(usize, u64),
    Fault,
}

pub const fn write(index: u32, value: u64) -> Write {
    match index {
        MICROCODE | DEBUG_CONTROL if value == 0 => Write::Ignore,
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

const fn attributes_are_valid(value: u64) -> bool {
    let mut left = 8;
    let mut rest = value;
    while left > 0 {
        if !matches!(rest & 0xff, 0 | 1 | 4..=7) {
            return false;
        }
        rest >>= 8;
        left -= 1;
    }
    true
}

pub const fn is_canonical(value: u64) -> bool {
    let top = value >> 47;
    top == 0 || top == 0x1_ffff
}

// SYSENTER and segment base registers live in the control structure, and the processor loads the
// listed ones for the guest, so these never exit.
const DIRECT: [u32; 6] = [
    0x174,
    0x175,
    0x176,
    0xc000_0100,
    0xc000_0101,
    KERNEL_GS_BASE,
];

// One eight-byte word of the interception bitmap: reads of low then high registers, then writes.
pub fn bitmap_word(word: usize) -> u64 {
    let mut intercepted = u64::MAX;
    let mut pass = |index: u32, writes: bool| {
        let half = usize::from(index >= 0xc000_0000);
        let bit = (index & 0x1fff) as usize;
        let at = (half + 2 * usize::from(writes)) * 128 + bit / 64;
        if at == word {
            intercepted &= !(1 << (bit % 64));
        }
    };
    for index in DIRECT {
        pass(index, false);
        pass(index, true);
    }
    for index in LISTED {
        pass(index, false);
    }
    intercepted
}
