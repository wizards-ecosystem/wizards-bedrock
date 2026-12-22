#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub struct Leaf {
    pub eax: u32,
    pub ebx: u32,
    pub ecx: u32,
    pub edx: u32,
}

const COUNTER_LEAF: u32 = 0x15;
const EXTENDED: u32 = 0x8000_0000;
const LAST_EXTENDED: u32 = 0x8000_0008;

const HYPERVISOR: u32 = 1 << 31;

const fn bits(list: &[u32]) -> u32 {
    let mut mask = 0;
    let mut at = 0;
    while at < list.len() {
        mask |= 1 << list[at];
        at += 1;
    }
    mask
}

// SSE3, PCLMULQDQ, SSSE3, CMPXCHG16B, SSE4.1, SSE4.2, MOVBE, POPCNT, AES.
const FEATURES_ECX: u32 = bits(&[0, 1, 9, 13, 19, 20, 22, 23, 25]);
// FPU, VME, DE, PSE, TSC, MSR, PAE, CX8, SEP, PGE, CMOV, PAT, PSE-36, CLFSH, MMX, FXSR, SSE, SSE2.
const FEATURES_EDX: u32 = bits(&[
    0, 1, 2, 3, 4, 5, 6, 8, 11, 13, 15, 16, 17, 19, 23, 24, 25, 26,
]);
// FSGSBASE, BMI1, SMEP, BMI2, ERMS, ADX, SMAP, CLFLUSHOPT, CLWB, SHA.
const STRUCTURED_EBX: u32 = bits(&[0, 3, 7, 8, 9, 19, 20, 23, 24, 29]);
// UMIP, GFNI, RDPID.
const STRUCTURED_ECX: u32 = bits(&[2, 8, 22]);
// FSRM, MD_CLEAR, SERIALIZE, ARCH_CAPABILITIES.
const STRUCTURED_EDX: u32 = bits(&[4, 10, 14, 29]);
// LAHF, LZCNT, PREFETCHW.
const EXTENDED_ECX: u32 = bits(&[0, 5, 8]);
// SYSCALL, NX, 1 GiB pages, RDTSCP, long mode.
const EXTENDED_EDX: u32 = bits(&[11, 20, 26, 27, 29]);
const INVARIANT_COUNTER: u32 = 1 << 8;

const CACHE_LINE_FIELD: u32 = 0xff00;
const ONE_PROCESSOR: u32 = 1 << 16;
const CACHE_LEAF_SHARING: u32 = !0xffff_c000;
const FOUR_LEVEL_ADDRESS_BITS: u32 = 48;

// One processor with no local APIC, no extended state past SSE, and nothing that a clone cannot
// carry. A leaf not named here reads zero.
pub fn answer(leaf: u32, subleaf: u32, counter_hz: u64, host: impl Fn(u32, u32) -> Leaf) -> Leaf {
    match leaf {
        0 => Leaf {
            eax: COUNTER_LEAF,
            ..host(0, 0)
        },
        1 => {
            let found = host(1, 0);
            Leaf {
                eax: found.eax,
                ebx: found.ebx & CACHE_LINE_FIELD | ONE_PROCESSOR,
                ecx: found.ecx & FEATURES_ECX | HYPERVISOR,
                edx: found.edx & FEATURES_EDX,
            }
        }
        2 => host(2, 0),
        4 => {
            let found = host(4, subleaf);
            Leaf {
                eax: found.eax & CACHE_LEAF_SHARING,
                ..found
            }
        }
        7 if subleaf == 0 && host(0, 0).eax >= 7 => {
            let found = host(7, 0);
            Leaf {
                eax: 0,
                ebx: found.ebx & STRUCTURED_EBX,
                ecx: found.ecx & STRUCTURED_ECX,
                edx: found.edx & STRUCTURED_EDX,
            }
        }
        // The counter runs at twice this crystal, so a rate up to 8.5 GHz fits the register.
        COUNTER_LEAF => Leaf {
            eax: 1,
            ebx: 2,
            ecx: (counter_hz / 2).min(u64::from(u32::MAX)) as u32,
            edx: 0,
        },
        EXTENDED..=LAST_EXTENDED => extended(leaf, host),
        _ => Leaf::default(),
    }
}

fn extended(leaf: u32, host: impl Fn(u32, u32) -> Leaf) -> Leaf {
    let last = host(EXTENDED, 0).eax.min(LAST_EXTENDED);
    if leaf > last {
        return Leaf::default();
    }
    match leaf {
        EXTENDED => Leaf {
            eax: last,
            ..Leaf::default()
        },
        0x8000_0001 => {
            let found = host(leaf, 0);
            Leaf {
                eax: 0,
                ebx: 0,
                ecx: found.ecx & EXTENDED_ECX,
                edx: found.edx & EXTENDED_EDX,
            }
        }
        0x8000_0002..=0x8000_0004 | 0x8000_0006 => host(leaf, 0),
        0x8000_0007 => Leaf {
            edx: INVARIANT_COUNTER,
            ..Leaf::default()
        },
        LAST_EXTENDED => {
            let physical = (host(leaf, 0).eax & 0xff).min(FOUR_LEVEL_ADDRESS_BITS);
            Leaf {
                eax: physical | FOUR_LEVEL_ADDRESS_BITS << 8,
                ..Leaf::default()
            }
        }
        _ => Leaf::default(),
    }
}
