#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

pub mod cache;
pub mod physical;
mod seed;
pub mod xstate;

pub use seed::SeedSource;

use core::fmt;

const ARCH_CAPABILITIES_BIT: u32 = 1 << 29;

const RTM_BIT: u32 = 1 << 11;

const IBRS_IBPB_BIT: u32 = 1 << 26;

const AMD_IBPB_BIT: u32 = 1 << 12;

const ARCH_CAPABILITIES_MSR: u32 = 0x0000_010A;

pub const SPEC_CTRL_MSR: u32 = 0x0000_0048;

const SPEC_CTRL_IBRS: u64 = 1 << 0;
const SPEC_CTRL_BHI_DIS_S: u64 = 1 << 10;

const BHI_CTRL_BIT: u32 = 1 << 4;

mod capability {
    pub(super) const RDCL_NO: u64 = 1 << 0;
    pub(super) const IBRS_ALL: u64 = 1 << 1;
    pub(super) const RSBA: u64 = 1 << 2;
    pub(super) const SKIP_L1DFL_VMENTRY: u64 = 1 << 3;
    pub(super) const MDS_NO: u64 = 1 << 5;
    pub(super) const TAA_NO: u64 = 1 << 8;
    pub(super) const SBDR_SSDP_NO: u64 = 1 << 13;
    pub(super) const FBSDP_NO: u64 = 1 << 14;
    pub(super) const PSDP_NO: u64 = 1 << 15;
    pub(super) const RFDS_NO: u64 = 1 << 27;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Cr4Additions(u64);

impl Cr4Additions {
    pub const fn extended_state() -> Self {
        Self((1 << 9) | (1 << 10) | (1 << 18))
    }

    pub const fn none() -> Self {
        Self(0)
    }

    #[must_use]
    pub const fn with_smep(self) -> Self {
        Self(self.0 | 1 << 20)
    }

    #[must_use]
    pub const fn with_smap(self) -> Self {
        Self(self.0 | 1 << 21)
    }

    #[must_use]
    pub const fn with_umip(self) -> Self {
        Self(self.0 | 1 << 11)
    }

    pub const fn apply(self, current: u64) -> u64 {
        current | self.0
    }
}

const HYPERVISOR_BIT: u32 = 1 << 31;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct CpuidLeaf {
    eax: u32,
    ebx: u32,
    ecx: u32,
    edx: u32,
}

impl CpuidLeaf {
    pub const fn new(eax: u32, ebx: u32, ecx: u32, edx: u32) -> Self {
        Self { eax, ebx, ecx, edx }
    }
}

pub const FEATURE_WORDS: usize = 11;

// The feature words of leaves 1, 7 (sub-leaves 0 and 1) and 0x8000_0001. The words left out name the
// model, the brand or one processor of the machine.
pub const fn feature_words(
    basic: CpuidLeaf,
    structured: [CpuidLeaf; 2],
    extended: CpuidLeaf,
) -> [u32; FEATURE_WORDS] {
    let [first, second] = structured;
    [
        basic.ecx,
        basic.edx,
        first.ebx,
        first.ecx,
        first.edx,
        second.eax,
        second.ebx,
        second.ecx,
        second.edx,
        extended.ecx,
        extended.edx,
    ]
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct ExecutionEnvironment {
    kind: ExecutionEnvironmentKind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum DmaHandoffPlatform {
    QemuTcg,
    #[cfg(feature = "qemu-kvm")]
    QemuKvm,
    Vmware,
}

impl DmaHandoffPlatform {
    pub const fn is_qemu(self) -> bool {
        match self {
            Self::QemuTcg => true,
            #[cfg(feature = "qemu-kvm")]
            Self::QemuKvm => true,
            Self::Vmware => false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ExecutionEnvironmentKind {
    QemuTcg,
    #[cfg(feature = "qemu-kvm")]
    QemuKvm,
    Vmware,
    Other,
}

impl ExecutionEnvironment {
    pub fn read(leaf_1_ecx: u32, read_hypervisor_base: impl FnOnce() -> CpuidLeaf) -> Self {
        if leaf_1_ecx & HYPERVISOR_BIT == 0 {
            return Self {
                kind: ExecutionEnvironmentKind::Other,
            };
        }

        let leaf = read_hypervisor_base();
        if leaf
            == CpuidLeaf::new(
                0x4000_0001,
                u32::from_le_bytes(*b"TCGT"),
                u32::from_le_bytes(*b"CGTC"),
                u32::from_le_bytes(*b"GTCG"),
            )
        {
            return Self {
                kind: ExecutionEnvironmentKind::QemuTcg,
            };
        }
        #[cfg(feature = "qemu-kvm")]
        if leaf
            == CpuidLeaf::new(
                0x4000_0001,
                u32::from_le_bytes(*b"KVMK"),
                u32::from_le_bytes(*b"VMKV"),
                u32::from_le_bytes(*b"M\0\0\0"),
            )
        {
            return Self {
                kind: ExecutionEnvironmentKind::QemuKvm,
            };
        }
        if leaf
            == CpuidLeaf::new(
                0x4000_0010,
                u32::from_le_bytes(*b"VMwa"),
                u32::from_le_bytes(*b"reVM"),
                u32::from_le_bytes(*b"ware"),
            )
        {
            Self {
                kind: ExecutionEnvironmentKind::Vmware,
            }
        } else {
            Self {
                kind: ExecutionEnvironmentKind::Other,
            }
        }
    }

    // A hypervisor leaf, unlike ACPI bytes in guest RAM, is out of every PCI requester's reach.
    pub const fn dma_handoff_platform(self) -> Option<DmaHandoffPlatform> {
        match self.kind {
            ExecutionEnvironmentKind::QemuTcg => Some(DmaHandoffPlatform::QemuTcg),
            #[cfg(feature = "qemu-kvm")]
            ExecutionEnvironmentKind::QemuKvm => Some(DmaHandoffPlatform::QemuKvm),
            ExecutionEnvironmentKind::Vmware => Some(DmaHandoffPlatform::Vmware),
            ExecutionEnvironmentKind::Other => None,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SharedKernelMappingReason {
    kind: SharedKernelMappingReasonKind,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SharedKernelMappingReasonKind {
    RdclNo,
    QemuTcg,
}

impl fmt::Display for SharedKernelMappingReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self.kind {
            SharedKernelMappingReasonKind::RdclNo => "rdcl_no",
            SharedKernelMappingReasonKind::QemuTcg => "qemu_tcg",
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct FrequencyHints {
    tsc_hz: Option<u64>,
    base_hz: Option<u64>,
}

impl FrequencyHints {
    pub fn from_leaves(ratio: Option<(u32, u32, u32)>, base_mhz: Option<u32>) -> Self {
        let tsc_hz = match ratio {
            Some((denominator, numerator, crystal_hz))
                if denominator != 0 && numerator != 0 && crystal_hz != 0 =>
            {
                let product = u64::from(crystal_hz).checked_mul(u64::from(numerator));
                match product {
                    Some(product) => product
                        .checked_add(u64::from(denominator) / 2)
                        .map(|rounded| rounded / u64::from(denominator))
                        .filter(|hz| *hz != 0),
                    None => None,
                }
            }
            _ => None,
        };
        let base_mhz = base_mhz.unwrap_or(0) & u32::from(u16::MAX);
        let base_hz = if base_mhz == 0 {
            None
        } else {
            Some(u64::from(base_mhz) * 1_000_000)
        };
        Self { tsc_hz, base_hz }
    }

    pub const fn tsc_hz(self) -> Option<u64> {
        self.tsc_hz
    }

    // Leaf 0x16 is only a nominal base frequency, so it never becomes a clock rate.
    pub const fn base_hz(self) -> Option<u64> {
        self.base_hz
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Speculation {
    capabilities: Option<u64>,
    transactional_memory: bool,
    predictor_barrier: bool,
    history_control: bool,
}

impl Speculation {
    // The MSR read faults unless the feature bit says it exists.
    pub fn read(
        leaf_7: CpuidLeaf,
        leaf_7_2: CpuidLeaf,
        address_size_leaf: CpuidLeaf,
        read_msr: impl FnOnce(u32) -> u64,
    ) -> Self {
        Self {
            capabilities: (leaf_7.edx & ARCH_CAPABILITIES_BIT != 0)
                .then(|| read_msr(ARCH_CAPABILITIES_MSR)),
            transactional_memory: leaf_7.ebx & RTM_BIT != 0,
            predictor_barrier: leaf_7.edx & IBRS_IBPB_BIT != 0
                || address_size_leaf.ebx & AMD_IBPB_BIT != 0,
            history_control: leaf_7_2.edx & BHI_CTRL_BIT != 0,
        }
    }

    pub const fn has_predictor_barrier(&self) -> bool {
        self.predictor_barrier
    }

    // Whether a guest that fills its own page tables cannot read this processor's L1 data cache.
    pub const fn guests_cannot_sample_l1(&self) -> bool {
        self.rdcl_no() || self.has(capability::SKIP_L1DFL_VMENTRY)
    }

    // Whether what a guest trained in its own ring 0 predicts no branch of the host's.
    pub const fn guests_cannot_steer_branches(&self) -> bool {
        self.enhanced_ibrs()
    }

    pub const fn capabilities(&self) -> Option<u64> {
        self.capabilities
    }

    const fn rdcl_no(&self) -> bool {
        self.has(capability::RDCL_NO)
    }

    const fn enhanced_ibrs(&self) -> bool {
        self.has(capability::IBRS_ALL)
    }

    const fn rsba(&self) -> bool {
        self.has(capability::RSBA)
    }

    const fn mds_no(&self) -> bool {
        self.has(capability::MDS_NO)
    }

    // `VERW` also clears what TAA, MMIO stale data and RFDS sample; TAA needs TSX to reach.
    pub const fn needs_buffer_clear(&self) -> bool {
        let taa_immune = self.has(capability::TAA_NO) || !self.transactional_memory;
        let mmio_immune = self.has(capability::SBDR_SSDP_NO)
            && self.has(capability::FBSDP_NO)
            && self.has(capability::PSDP_NO);
        !(self.mds_no() && taa_immune && mmio_immune && self.has(capability::RFDS_NO))
    }

    pub const fn wants_boot_ibrs(&self) -> bool {
        self.enhanced_ibrs()
    }

    pub const fn spec_ctrl_after(&self, current: u64) -> u64 {
        let mut wanted = current;
        if self.wants_boot_ibrs() {
            wanted |= SPEC_CTRL_IBRS;
        }
        if self.history_control {
            wanted |= SPEC_CTRL_BHI_DIS_S;
        }
        wanted
    }

    const fn has(&self, bit: u64) -> bool {
        matches!(self.capabilities, Some(bits) if bits & bit != 0)
    }
}

pub const fn shared_kernel_mapping_reason(
    speculation: &Speculation,
    execution: ExecutionEnvironment,
) -> Option<SharedKernelMappingReason> {
    if speculation.rdcl_no() {
        return Some(SharedKernelMappingReason {
            kind: SharedKernelMappingReasonKind::RdclNo,
        });
    }
    match execution.kind {
        ExecutionEnvironmentKind::QemuTcg => Some(SharedKernelMappingReason {
            kind: SharedKernelMappingReasonKind::QemuTcg,
        }),
        #[cfg(feature = "qemu-kvm")]
        ExecutionEnvironmentKind::QemuKvm => None,
        ExecutionEnvironmentKind::Vmware | ExecutionEnvironmentKind::Other => None,
    }
}

impl fmt::Display for Speculation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Some(bits) = self.capabilities else {
            return formatter.write_str("describes no speculation capabilities");
        };
        write!(formatter, "capabilities {bits:#x}")?;
        for (present, name) in [
            (self.rdcl_no(), "rdcl_no"),
            (self.enhanced_ibrs(), "ibrs_all"),
            (self.rsba(), "rsba"),
            (self.mds_no(), "mds_no"),
            (self.has(capability::TAA_NO), "taa_no"),
            (self.has(capability::SBDR_SSDP_NO), "sbdr_ssdp_no"),
            (self.has(capability::FBSDP_NO), "fbsdp_no"),
            (self.has(capability::PSDP_NO), "psdp_no"),
            (self.has(capability::RFDS_NO), "rfds_no"),
        ] {
            if present {
                write!(formatter, " {name}")?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
