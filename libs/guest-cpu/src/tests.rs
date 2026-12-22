use crate::cpuid::{Leaf, answer};
use crate::msr;

#[test]
fn a_guest_sees_no_feature_the_engine_does_not_carry() {
    let host = |leaf, _| match leaf {
        0 => Leaf {
            eax: 0x1f,
            ..Leaf::default()
        },
        0x8000_0000 => Leaf {
            eax: 0x8000_0008,
            ..Leaf::default()
        },
        _ => Leaf {
            eax: u32::MAX,
            ebx: u32::MAX,
            ecx: u32::MAX,
            edx: u32::MAX,
        },
    };
    let ask = |leaf| answer(leaf, 0, 3_000_000_000, host);
    // MONITOR, VMX, FMA, PCID, x2APIC, deadline timer, XSAVE, OSXSAVE, AVX, F16C and RDRAND.
    for bit in [3, 5, 12, 17, 21, 24, 26, 27, 28, 29, 30] {
        assert_eq!(ask(1).ecx & 1 << bit, 0, "feature {bit}");
    }
    // Machine checks, local APIC, memory type ranges and hyperthreading.
    for bit in [7, 9, 12, 14, 28] {
        assert_eq!(ask(1).edx & 1 << bit, 0, "feature {bit}");
    }
    assert_eq!(ask(7).ebx & (1 << 5 | 1 << 16 | 1 << 18), 0);
    assert_eq!(ask(0xd), Leaf::default());
    assert_eq!(ask(0x15).ecx, 1_500_000_000);
}

#[test]
fn the_bitmap_passes_only_what_the_processor_swaps() {
    let intercepts = |index: u32, writes: bool| {
        let half = usize::from(index >= 0xc000_0000);
        let bit = (index & 0x1fff) as usize;
        let word = msr::bitmap_word((half + 2 * usize::from(writes)) * 128 + bit / 64);
        word >> (bit % 64) & 1 != 0
    };
    assert!(!intercepts(msr::KERNEL_GS_BASE, true));
    assert!(!intercepts(0xc000_0082, false) && intercepts(0xc000_0082, true));
    assert!(intercepts(0xc000_0080, false) && intercepts(0x48, true) && intercepts(0x1b, false));
}
