use core::arch::asm;
use core::arch::x86_64::__cpuid_count;
use core::fmt;

use crate::mm::pool::{self, ArenaFrame, ArenaId, Earmark, FrameKind, SealedFrame};
use crate::mm::slab::ObjectPage;
use crate::sync::ThreadContext;

use super::apic;
use super::interrupt;
use super::msr;
use super::paging::Flush;
use super::percpu;
use super::segment;
use super::table::TablePointer;
use super::xstate;

const FEATURE_CONTROL: u32 = 0x3a;
const VMX_BASIC: u32 = 0x480;
const VMX_PIN_CONTROLS: u32 = 0x481;
const VMX_PRIMARY_CONTROLS: u32 = 0x482;
const VMX_EXIT_CONTROLS: u32 = 0x483;
const VMX_ENTRY_CONTROLS: u32 = 0x484;
const VMX_SECONDARY_CONTROLS: u32 = 0x48b;
const VMX_EPT_CAPABILITIES: u32 = 0x48c;
const VMX_TRUE_PIN_CONTROLS: u32 = 0x48d;
const VMX_TRUE_PRIMARY_CONTROLS: u32 = 0x48e;
const VMX_TRUE_EXIT_CONTROLS: u32 = 0x48f;
const VMX_TRUE_ENTRY_CONTROLS: u32 = 0x490;
const VMX_CR0_FIXED0: u32 = 0x486;
const VMX_CR0_FIXED1: u32 = 0x487;
const VMX_CR4_FIXED0: u32 = 0x488;
const VMX_CR4_FIXED1: u32 = 0x489;
const IA32_EFER: u32 = 0xc000_0080;
const IA32_FS_BASE: u32 = 0xc000_0100;
const IA32_GS_BASE: u32 = 0xc000_0101;
const IA32_SYSENTER_CS: u32 = 0x174;
const IA32_SYSENTER_ESP: u32 = 0x175;
const IA32_SYSENTER_EIP: u32 = 0x176;
const VMXE: u64 = 1 << 13;
const CR4_OSXSAVE: u64 = 1 << 18;
const EXTERNAL_INTERRUPT_EXITING: u32 = 1 << 0;
const NMI_EXITING: u32 = 1 << 3;
const ACTIVATE_SECONDARY: u32 = 1 << 31;
const ENABLE_EPT: u32 = 1 << 1;
const UNRESTRICTED_GUEST: u32 = 1 << 7;
const HOST_ADDRESS_SIZE: u32 = 1 << 9;
const EXIT_LOAD_EFER: u32 = 1 << 21;
const ENTRY_LOAD_EFER: u32 = 1 << 15;
const ENTRY_IA32E_GUEST: u32 = 1 << 9;
const CR0_PE: u64 = 1;
const CR0_PG: u64 = 1 << 31;
const CR4_PAE: u64 = 1 << 5;
const EFER_LME_LMA: u64 = (1 << 8) | (1 << 10);
const EXPECTED_EXIT: u64 = 18;
const EXTERNAL_INTERRUPT_EXIT: u64 = 1;
const EXCEPTION_OR_NMI_EXIT: u64 = 0;
const EXIT_INTERRUPTION_INFORMATION: u64 = 0x4404;
const INTERRUPT_INFORMATION_KIND: u64 = (1 << 31) | (7 << 8) | 0xff;
const NMI_INTERRUPTION_INFORMATION: u64 = (1 << 31) | (2 << 8) | 2;
const MAX_EXTERNAL_EXITS: usize = 8;
const MAX_PENDING_POLLS: usize = 1_000_000;
const EPT_VIOLATION: u64 = 48;
const EXIT_QUALIFICATION: u64 = 0x6400;
const EXIT_GUEST_PHYSICAL_ADDRESS: u64 = 0x2400;
const EXIT_INSTRUCTION_LENGTH: u64 = 0x440c;
const GUEST_RIP: u64 = 0x681e;
const PIN_DEFAULTS: u32 = 0x0000_0016;
const PRIMARY_DEFAULTS: u32 = 0x0401_e172;
const EXIT_DEFAULTS: u32 = 0x0003_6dff;
const ENTRY_DEFAULTS: u32 = 0x0000_11ff;
const GUEST_DATA_GPA: u64 = 0x1000;
const GUEST_DATA_VALUE: u8 = 0x5a;
const GUEST_SPARSE_GPA: u64 = 0xf000;
const GUEST_SPARSE_FIRST: u8 = 0xa5;
const GUEST_SPARSE_RESUMED: u8 = 0xc3;
const GUEST_GENERATED_GPA: u64 = 0x2000;
const GUEST_PML4_GPA: u64 = 0x3000;
const GUEST_PDPT_GPA: u64 = 0x4000;
const GUEST_PD_GPA: u64 = 0x5000;
const GUEST_LOW_PT_GPA: u64 = 0x6000;
const GUEST_HIGH_PT_GPA: u64 = 0x7000;
const GUEST_LONG_RIP: u64 = 0x100;
const GUEST_LONG_VMCALL_RIP: u64 = GUEST_LONG_RIP + 26;
const GUEST_LONG_VALUE: u64 = 0x1122_3344_5566_7788;
const GUEST_GDT_GVA: u64 = 0x200;
const GUEST_TSS_GVA: u64 = 0x1100;
const FIRST_VMCALL_RIP: u64 = 35;
const SECOND_VMCALL_RIP: u64 = 51;
const EPT_PAGE_BYTES: u64 = 4096;
const EPT_LEAVES: u64 = 512;
const EPT_REGION_BYTES: u64 = EPT_PAGE_BYTES * EPT_LEAVES;
const EPT_REGIONS: u64 = 512;
const EPT_GUEST_BYTES: u64 = EPT_REGION_BYTES * EPT_REGIONS;
const REGION_CHUNKS: usize = 8;
const REGIONS_PER_CHUNK: usize = 64;
const SLOT_PAGES: usize = 8;
const GUEST_PAGE_SLOTS: usize = 64;
const INITIAL_GUEST_OWNER_FRAMES: u32 = 4;
const INITIAL_GUEST_DATA_FRAMES: u32 = 3;
const EXTRA_GUEST_WITNESS_PAGES: u32 = 13;
const GUEST_PAGING_FRAMES: u32 = 5;
const _: () = assert!(
    REGION_CHUNKS * REGIONS_PER_CHUNK == EPT_REGIONS as usize
        && SLOT_PAGES * GUEST_PAGE_SLOTS == EPT_LEAVES as usize,
    "guest owner indices must cover every EPT directory and leaf entry"
);
const _: () = assert!(
    xstate::CEILING * 2 <= EPT_PAGE_BYTES as usize,
    "a virtual processor's XSTATE images exceed one frame"
);

#[repr(C)]
#[derive(Default)]
struct GuestRegisters {
    rax: u64,
    rbx: u64,
    rcx: u64,
    rdx: u64,
    rsi: u64,
    rdi: u64,
    rbp: u64,
    rsp: u64,
    r8: u64,
    r9: u64,
    r10: u64,
    r11: u64,
    r12: u64,
    r13: u64,
    r14: u64,
    r15: u64,
}

impl GuestRegisters {
    fn initial() -> Self {
        Self {
            rsp: 0x800,
            r8: 0x108,
            r9: 0x109,
            r10: 0x110,
            r11: 0x111,
            r12: 0x112,
            r13: 0x113,
            r14: 0x114,
            r15: 0x115,
            ..Self::default()
        }
    }

    fn expect_smoke(&self) -> Result<(), Failure> {
        let expected = Self {
            rax: 0x1234,
            rbx: 0x5678,
            rcx: 0x9abc,
            rdx: 0xdef0,
            rsi: 0x4321,
            rdi: 0x8765,
            rbp: 0xcba9,
            ..Self::initial()
        };
        for (name, actual, expected) in [
            ("RAX", self.rax, expected.rax),
            ("RBX", self.rbx, expected.rbx),
            ("RCX", self.rcx, expected.rcx),
            ("RDX", self.rdx, expected.rdx),
            ("RSI", self.rsi, expected.rsi),
            ("RDI", self.rdi, expected.rdi),
            ("RBP", self.rbp, expected.rbp),
            ("RSP", self.rsp, expected.rsp),
            ("R8", self.r8, expected.r8),
            ("R9", self.r9, expected.r9),
            ("R10", self.r10, expected.r10),
            ("R11", self.r11, expected.r11),
            ("R12", self.r12, expected.r12),
            ("R13", self.r13, expected.r13),
            ("R14", self.r14, expected.r14),
            ("R15", self.r15, expected.r15),
        ] {
            if actual != expected {
                return Err(Failure::UnexpectedGuestRegister(name, actual));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Failure {
    Unsupported(&'static str),
    NoMemory,
    InvalidEptState,
    Instruction(&'static str, u64),
    Vmwrite(u64),
    UnexpectedExit(u64),
    UnexpectedInstructionLength(u64),
    UnexpectedGuestRip { expected: u64, actual: u64 },
    InvalidGuestAddress(u64),
    DuplicateGuestAddress(u64),
    GuestDataUnreadable,
    UnexpectedGuestData(u8),
    UnexpectedGuestSparse(u8, u8),
    UnexpectedGuestWord(u16),
    UnexpectedGuestX87Control(u16),
    UnexpectedHostX87Control(u16),
    UnexpectedGuestRegister(&'static str, u64),
    UnexpectedEptViolation { qualification: u64, address: u64 },
    UnexpectedGeneratedCode,
    ExternalInterruptNotPending,
    ExternalInterruptBudget,
    ExternalInterruptExitMissing,
    NativeInterruptNotServiced,
    UnexpectedLongGuestValue(u64),
}

impl fmt::Display for Failure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported(reason) => write!(formatter, "unsupported {reason}"),
            Self::NoMemory => formatter.write_str("no VMX frames"),
            Self::InvalidEptState => formatter.write_str("EPT ownership already transferred"),
            Self::Instruction(operation, flags) => {
                write!(formatter, "{operation} failed with flags {flags:#x}")
            }
            Self::Vmwrite(field) => write!(formatter, "VMWRITE failed at {field:#x}"),
            Self::UnexpectedExit(reason) => write!(formatter, "unexpected VM exit {reason:#x}"),
            Self::UnexpectedInstructionLength(length) => {
                write!(formatter, "unexpected VM exit instruction length {length}")
            }
            Self::UnexpectedGuestRip { expected, actual } => {
                write!(formatter, "guest RIP {actual:#x}, expected {expected:#x}")
            }
            Self::InvalidGuestAddress(address) => {
                write!(
                    formatter,
                    "guest address {address:#x} is outside the EPT table"
                )
            }
            Self::DuplicateGuestAddress(address) => {
                write!(formatter, "guest address {address:#x} is already mapped")
            }
            Self::GuestDataUnreadable => formatter.write_str("guest data frame is unreadable"),
            Self::UnexpectedGuestData(value) => {
                write!(formatter, "guest data holds {value:#x} after VM exit")
            }
            Self::UnexpectedGuestSparse(first, resumed) => write!(
                formatter,
                "guest sparse data holds {first:#x} and {resumed:#x} after VM exit"
            ),
            Self::UnexpectedGuestWord(value) => {
                write!(
                    formatter,
                    "guest resumed word holds {value:#x} after VM exit"
                )
            }
            Self::UnexpectedGuestX87Control(value) => {
                write!(formatter, "guest x87 control is {value:#x} after VMRESUME")
            }
            Self::UnexpectedHostX87Control(value) => {
                write!(formatter, "host x87 control is {value:#x} after VM exit")
            }
            Self::UnexpectedGuestRegister(name, value) => {
                write!(formatter, "guest {name} holds {value:#x} after VM exit")
            }
            Self::UnexpectedEptViolation {
                qualification,
                address,
            } => write!(
                formatter,
                "unexpected EPT violation at {address:#x} with qualification {qualification:#x}"
            ),
            Self::UnexpectedGeneratedCode => {
                formatter.write_str("guest-generated code is incomplete")
            }
            Self::ExternalInterruptNotPending => {
                formatter.write_str("self-reschedule interrupt did not become pending")
            }
            Self::ExternalInterruptBudget => {
                formatter.write_str("guest exceeded the external-interrupt exit budget")
            }
            Self::ExternalInterruptExitMissing => {
                formatter.write_str("pending interrupt did not cause a VM exit")
            }
            Self::NativeInterruptNotServiced => {
                formatter.write_str("native reschedule interrupt was not serviced")
            }
            Self::UnexpectedLongGuestValue(value) => {
                write!(formatter, "long-mode guest data holds {value:#x}")
            }
        }
    }
}

struct Pages {
    vmxon: ArenaFrame,
    vmcs: ArenaFrame,
    ept: Option<Ept>,
    extended: ExtendedState,
}

pub struct Vcpu {
    pages: UnsealedPages,
}

impl fmt::Debug for Vcpu {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Vcpu")
    }
}

impl Vcpu {
    pub fn new(context: &mut ThreadContext, arena: ArenaId) -> Result<Self, Failure> {
        Ok(Self {
            pages: UnsealedPages::new(context, arena)?,
        })
    }

    pub fn smoke(self, context: &mut ThreadContext) -> Result<(), Failure> {
        let arena = self.pages.vmxon.arena();
        let mut earmark = pool::earmark(
            context,
            arena,
            INITIAL_GUEST_OWNER_FRAMES
                + INITIAL_GUEST_DATA_FRAMES
                + EXTRA_GUEST_WITNESS_PAGES
                + GUEST_PAGING_FRAMES,
        )
        .map_err(|_| Failure::NoMemory)?;
        let extended = earmark
            .take(FrameKind::ArenaData)
            .ok_or(Failure::NoMemory)?;
        let mut metadata = || {
            earmark
                .take(FrameKind::ArenaObject)
                .ok_or(Failure::NoMemory)
        };
        let metadata = [metadata()?, metadata()?, metadata()?, metadata()?];
        let sparse = earmark
            .take(FrameKind::ArenaData)
            .ok_or(Failure::NoMemory)?;
        let generated = earmark
            .take(FrameKind::ArenaData)
            .ok_or(Failure::NoMemory)?;
        smoke(
            self.pages
                .seal(context, extended, metadata, sparse, generated, &mut earmark)?,
            context,
        )
    }
}

struct UnsealedPages {
    vmxon: ArenaFrame,
    vmcs: ArenaFrame,
    ept: UnsealedEpt,
}

struct ExtendedState {
    frame: ArenaFrame,
    phase: ExtendedPhase,
}

enum ExtendedPhase {
    Uninitialized,
    Host,
    Guest,
}

impl ExtendedState {
    fn pointer(&self) -> *mut u8 {
        crate::mm::direct_pointer(self.frame.address(), EPT_PAGE_BYTES)
            .unwrap_or_else(|| panic!("a virtual processor lost its XSTATE frame"))
    }

    fn prepare(&mut self) {
        assert!(
            matches!(self.phase, ExtendedPhase::Uninitialized),
            "a virtual processor initialized XSTATE twice"
        );
        let guest = self.pointer().wrapping_add(xstate::CEILING);
        // SAFETY: this owned frame provides an exclusive 1024-byte guest image within its direct map.
        unsafe { xstate::write_initial(guest) };
        self.phase = ExtendedPhase::Host;
    }

    fn enter(&mut self) {
        assert!(
            matches!(self.phase, ExtendedPhase::Host),
            "a virtual processor entered with guest XSTATE live"
        );
        let host = self.pointer();
        // SAFETY: the owned frame provides an exclusive aligned host image sized by the XSTATE policy.
        unsafe { xstate::save(host) };
        // SAFETY: `prepare` initialized the disjoint aligned guest image in the same owned frame.
        unsafe { xstate::restore(host.wrapping_add(xstate::CEILING)) };
        self.phase = ExtendedPhase::Guest;
    }

    fn leave(&mut self, exited: bool) {
        assert!(
            matches!(self.phase, ExtendedPhase::Guest),
            "a virtual processor exited without guest XSTATE"
        );
        let host = self.pointer();
        if exited {
            // SAFETY: the guest image is exclusive and aligned, and the VM exit retained host XCR0.
            unsafe { xstate::save(host.wrapping_add(xstate::CEILING)) };
        }
        // SAFETY: `enter` saved the host image before the corresponding VM entry attempt.
        unsafe { xstate::restore(host) };
        self.phase = ExtendedPhase::Host;
    }
}

struct UnsealedEpt {
    pml4: ArenaFrame,
    pdpt: ArenaFrame,
    directory: ArenaFrame,
    table: ArenaFrame,
    guest: ArenaFrame,
    data: ArenaFrame,
}

struct Ept {
    pml4: ArenaFrame,
    pdpt: ArenaFrame,
    directory: ArenaFrame,
    pages: GuestPageSet,
}

enum GuestPage {
    Executable(SealedFrame),
    Writable(ArenaFrame),
    Revoked(ArenaFrame),
}

struct GuestEntry {
    index: u32,
    page: GuestPage,
}

struct GuestSlots {
    entries: [Option<GuestEntry>; GUEST_PAGE_SLOTS],
}

struct GuestRegion {
    table: ArenaFrame,
    slots: [Option<ObjectPage<GuestSlots, 1>>; SLOT_PAGES],
}

struct RegionChunk {
    regions: [Option<ObjectPage<GuestRegion, 1>>; REGIONS_PER_CHUNK],
}

struct RegionDirectory {
    chunks: [Option<ObjectPage<RegionChunk, 1>>; REGION_CHUNKS],
}

struct GuestPageSet(ObjectPage<RegionDirectory, 1>);

fn owner_page<T>(frame: ArenaFrame, value: T) -> ObjectPage<T, 1> {
    let mut page = ObjectPage::<T, 1>::open(frame, 0);
    let issued = page
        .insert_with(|| value)
        .unwrap_or_else(|| panic!("a new guest owner page refused its only slot"));
    assert!(
        issued.slot == 0 && issued.generation == 0,
        "a new guest owner page has the wrong identity"
    );
    page
}

impl GuestPage {
    fn leaf(&self) -> Leaf<'_> {
        match self {
            Self::Executable(frame) => Leaf::Executable(frame),
            Self::Writable(frame) => Leaf::Writable(frame),
            Self::Revoked(_) => panic!("a revoked guest page has no EPT leaf"),
        }
    }

    fn retire(self, flush: &mut Flush) {
        match self {
            Self::Executable(frame) => frame.release(flush),
            Self::Writable(frame) | Self::Revoked(frame) => drop(frame),
        }
    }
}

impl GuestPageSet {
    fn new(metadata: [ArenaFrame; 4], table: ArenaFrame) -> Self {
        let [root_frame, chunk_frame, region_frame, slot_frame] = metadata;
        let slots = owner_page(
            slot_frame,
            GuestSlots {
                entries: [const { None }; GUEST_PAGE_SLOTS],
            },
        );
        let mut region = owner_page(
            region_frame,
            GuestRegion {
                table,
                slots: core::array::from_fn(|_| None),
            },
        );
        region
            .get_mut(0, 0)
            .unwrap_or_else(|| panic!("a new guest region lost its owner"))
            .slots[0] = Some(slots);
        let mut chunk = owner_page(
            chunk_frame,
            RegionChunk {
                regions: core::array::from_fn(|_| None),
            },
        );
        chunk
            .get_mut(0, 0)
            .unwrap_or_else(|| panic!("a new guest chunk lost its owner"))
            .regions[0] = Some(region);
        let mut root = owner_page(
            root_frame,
            RegionDirectory {
                chunks: core::array::from_fn(|_| None),
            },
        );
        root.get_mut(0, 0)
            .unwrap_or_else(|| panic!("a new guest directory lost its owner"))
            .chunks[0] = Some(chunk);
        Self(root)
    }

    fn root(&self) -> &RegionDirectory {
        self.0
            .get(0, 0)
            .unwrap_or_else(|| panic!("a guest directory lost its owner"))
    }

    fn root_mut(&mut self) -> &mut RegionDirectory {
        self.0
            .get_mut(0, 0)
            .unwrap_or_else(|| panic!("a guest directory lost its owner"))
    }

    fn region(&self, index: usize) -> Option<&GuestRegion> {
        self.root()
            .chunks
            .get(index / REGIONS_PER_CHUNK)?
            .as_ref()?
            .get(0, 0)?
            .regions
            .get(index % REGIONS_PER_CHUNK)?
            .as_ref()?
            .get(0, 0)
    }

    fn region_mut(&mut self, index: usize) -> Option<&mut GuestRegion> {
        self.root_mut()
            .chunks
            .get_mut(index / REGIONS_PER_CHUNK)?
            .as_mut()?
            .get_mut(0, 0)?
            .regions
            .get_mut(index % REGIONS_PER_CHUNK)?
            .as_mut()?
            .get_mut(0, 0)
    }

    fn entry(&self, index: u32) -> Option<&GuestEntry> {
        let page = index as usize;
        self.region(page / EPT_LEAVES as usize)?
            .slots
            .get(page / GUEST_PAGE_SLOTS % SLOT_PAGES)?
            .as_ref()?
            .get(0, 0)?
            .entries
            .get(page % GUEST_PAGE_SLOTS)?
            .as_ref()
    }

    fn map_guest(
        &mut self,
        context: &mut ThreadContext,
        directory: &mut ArenaFrame,
        gpa: u64,
        page: GuestPage,
    ) -> Result<(), (Failure, GuestPage)> {
        if !gpa.is_multiple_of(EPT_PAGE_BYTES) || gpa >= EPT_GUEST_BYTES {
            return Err((Failure::InvalidGuestAddress(gpa), page));
        }
        let (kind, arena) = match &page {
            GuestPage::Executable(frame) => (frame.kind(), frame.arena()),
            GuestPage::Writable(frame) => (frame.kind(), frame.arena()),
            GuestPage::Revoked(_) => return Err((Failure::InvalidEptState, page)),
        };
        if kind != FrameKind::ArenaData || arena != directory.arena() {
            return Err((Failure::Unsupported("guest page frame owner"), page));
        }
        let index = (gpa / EPT_PAGE_BYTES) as u32;
        if self.entry(index).is_some() {
            return Err((Failure::DuplicateGuestAddress(gpa), page));
        }
        let region_index = (gpa / EPT_REGION_BYTES) as usize;
        let chunk_index = region_index / REGIONS_PER_CHUNK;
        let region_in_chunk = region_index % REGIONS_PER_CHUNK;
        let slot_page = (index as usize / GUEST_PAGE_SLOTS) % SLOT_PAGES;
        let slot_index = index as usize % GUEST_PAGE_SLOTS;
        let chunk_missing = self.root().chunks[chunk_index].is_none();
        let region_missing = self.region(region_index).is_none();
        let slot_missing = self
            .region(region_index)
            .and_then(|region| region.slots[slot_page].as_ref())
            .is_none();
        let mut directory_leaf = [0; 8];
        if !directory.read_at(region_index * 8, &mut directory_leaf) {
            return Err((Failure::NoMemory, page));
        }
        let expected = self
            .region(region_index)
            .map_or(0, |region| region.table.address().get() | 7);
        if u64::from_le_bytes(directory_leaf) != expected {
            return Err((Failure::InvalidEptState, page));
        }
        let needed = usize::from(chunk_missing)
            + usize::from(slot_missing)
            + 2 * usize::from(region_missing);
        let mut earmark = if needed == 0 {
            None
        } else {
            match pool::earmark(context, directory.arena(), needed as u32) {
                Ok(earmark) => Some(earmark),
                Err(_) => return Err((Failure::NoMemory, page)),
            }
        };
        let mut take = |kind| {
            earmark
                .as_mut()
                .and_then(|earmark| earmark.take(kind))
                .unwrap_or_else(|| panic!("guest page metadata outran its reservation"))
        };
        if chunk_missing {
            self.root_mut().chunks[chunk_index] = Some(owner_page(
                take(FrameKind::ArenaObject),
                RegionChunk {
                    regions: core::array::from_fn(|_| None),
                },
            ));
        }
        if region_missing {
            let table = take(FrameKind::Table);
            let address = table.address().get();
            self.root_mut().chunks[chunk_index]
                .as_mut()
                .unwrap_or_else(|| panic!("a guest chunk vanished before region insertion"))
                .get_mut(0, 0)
                .unwrap_or_else(|| panic!("a guest chunk lost its owner"))
                .regions[region_in_chunk] = Some(owner_page(
                take(FrameKind::ArenaObject),
                GuestRegion {
                    table,
                    slots: core::array::from_fn(|_| None),
                },
            ));
            assert!(
                directory.write_at(region_index * 8, &(address | 7).to_le_bytes()),
                "a guest directory refused a reserved region"
            );
        }
        if slot_missing {
            self.region_mut(region_index)
                .unwrap_or_else(|| panic!("a guest region vanished before slot insertion"))
                .slots[slot_page] = Some(owner_page(
                take(FrameKind::ArenaObject),
                GuestSlots {
                    entries: [const { None }; GUEST_PAGE_SLOTS],
                },
            ));
        }
        let region = self
            .region_mut(region_index)
            .unwrap_or_else(|| panic!("a guest region vanished before mapping"));
        let slot = &mut region.slots[slot_page]
            .as_mut()
            .unwrap_or_else(|| panic!("a guest slot page vanished before mapping"))
            .get_mut(0, 0)
            .unwrap_or_else(|| panic!("a guest slot page lost its owner"))
            .entries[slot_index];
        *slot = Some(GuestEntry { index, page });
        if let Err(reason) = map_leaf(
            &mut region.table,
            gpa,
            slot.as_ref()
                .unwrap_or_else(|| panic!("a guest page vanished before mapping"))
                .page
                .leaf(),
        ) {
            let page = slot
                .take()
                .unwrap_or_else(|| panic!("a refused guest page vanished"))
                .page;
            return Err((reason, page));
        }
        Ok(())
    }

    fn read_writable(&self, gpa: u64, offset: usize, into: &mut [u8]) -> bool {
        if gpa >= EPT_GUEST_BYTES {
            return false;
        }
        self.entry((gpa / EPT_PAGE_BYTES) as u32)
            .is_some_and(|entry| match &entry.page {
                GuestPage::Writable(frame) => frame.read_at(offset, into),
                GuestPage::Executable(_) | GuestPage::Revoked(_) => false,
            })
    }

    fn revoke_writable(&mut self, gpa: u64, eptp: u64) -> Result<(), Failure> {
        if !gpa.is_multiple_of(EPT_PAGE_BYTES) || gpa >= EPT_GUEST_BYTES {
            return Err(Failure::InvalidGuestAddress(gpa));
        }
        let index = (gpa / EPT_PAGE_BYTES) as u32;
        let region = self
            .region_mut((gpa / EPT_REGION_BYTES) as usize)
            .ok_or(Failure::InvalidGuestAddress(gpa))?;
        let slot = &mut region.slots[index as usize / GUEST_PAGE_SLOTS % SLOT_PAGES]
            .as_mut()
            .ok_or(Failure::InvalidGuestAddress(gpa))?
            .get_mut(0, 0)
            .ok_or(Failure::InvalidEptState)?
            .entries[index as usize % GUEST_PAGE_SLOTS];
        let entry = slot.as_ref().ok_or(Failure::InvalidGuestAddress(gpa))?;
        let GuestPage::Writable(frame) = &entry.page else {
            return Err(Failure::InvalidEptState);
        };
        let offset = index as usize % EPT_LEAVES as usize * 8;
        let mut leaf = [0; 8];
        if !region.table.read_at(offset, &mut leaf)
            || u64::from_le_bytes(leaf) != (frame.address().get() | 3 | (6 << 3))
        {
            return Err(Failure::InvalidEptState);
        }
        if !region.table.write_at(offset, &[0; 8]) {
            return Err(Failure::NoMemory);
        }
        invept(eptp)?;
        let GuestEntry { index, page } = slot
            .take()
            .unwrap_or_else(|| panic!("a revoked guest page lost its owner"));
        let GuestPage::Writable(frame) = page else {
            panic!("a revoked guest page changed state");
        };
        *slot = Some(GuestEntry {
            index,
            page: GuestPage::Revoked(frame),
        });
        Ok(())
    }

    fn seal_revoked(&mut self, gpa: u64, context: &mut ThreadContext) -> Result<(), Failure> {
        if !gpa.is_multiple_of(EPT_PAGE_BYTES) || gpa >= EPT_GUEST_BYTES {
            return Err(Failure::InvalidGuestAddress(gpa));
        }
        let index = (gpa / EPT_PAGE_BYTES) as u32;
        let region = self
            .region_mut((gpa / EPT_REGION_BYTES) as usize)
            .ok_or(Failure::InvalidGuestAddress(gpa))?;
        let slot = &mut region.slots[index as usize / GUEST_PAGE_SLOTS % SLOT_PAGES]
            .as_mut()
            .ok_or(Failure::InvalidGuestAddress(gpa))?
            .get_mut(0, 0)
            .ok_or(Failure::InvalidEptState)?
            .entries[index as usize % GUEST_PAGE_SLOTS];
        if !matches!(
            slot.as_ref().map(|entry| &entry.page),
            Some(GuestPage::Revoked(_))
        ) {
            return Err(Failure::InvalidEptState);
        }
        let GuestEntry { index, page } = slot
            .take()
            .unwrap_or_else(|| panic!("a revoked guest page lost its owner"));
        let GuestPage::Revoked(frame) = page else {
            panic!("a revoked guest page changed state");
        };
        let mut flush = Flush::none();
        let sealed = ArenaFrame::seal_batch(
            [Some(frame), None, None, None, None, None, None, None],
            &mut flush,
        );
        flush.wait(context);
        let frame = sealed
            .into_iter()
            .next()
            .flatten()
            .unwrap_or_else(|| panic!("a revoked guest page did not seal"))
            .finish()
            .unwrap_or_else(|_| panic!("a revoked guest page seal did not flush"));
        *slot = Some(GuestEntry {
            index,
            page: GuestPage::Executable(frame),
        });
        map_leaf(
            &mut region.table,
            gpa,
            slot.as_ref()
                .unwrap_or_else(|| panic!("a sealed guest page lost its owner"))
                .page
                .leaf(),
        )
    }

    fn retire(mut self, directory: &mut ArenaFrame, flush: &mut Flush) {
        for (chunk_index, chunk) in self.root_mut().chunks.iter_mut().enumerate() {
            let Some(mut chunk) = chunk.take() else {
                continue;
            };
            let regions = &mut chunk
                .get_mut(0, 0)
                .unwrap_or_else(|| panic!("a retired guest chunk lost its owner"))
                .regions;
            for (region_in_chunk, region) in regions.iter_mut().enumerate() {
                let Some(mut region) = region.take() else {
                    continue;
                };
                let owned = region
                    .get_mut(0, 0)
                    .unwrap_or_else(|| panic!("a retired guest region lost its owner"));
                for slot_page in &mut owned.slots {
                    let Some(mut slot_page) = slot_page.take() else {
                        continue;
                    };
                    let slots = slot_page
                        .get_mut(0, 0)
                        .unwrap_or_else(|| panic!("a retired guest slot page lost its owner"));
                    for slot in &mut slots.entries {
                        if let Some(entry) = slot.take() {
                            assert!(
                                owned.table.write_at(
                                    entry.index as usize % EPT_LEAVES as usize * 8,
                                    &[0; 8]
                                ),
                                "a retired EPT refused guest leaf removal"
                            );
                            entry.page.retire(flush);
                        }
                    }
                    slot_page.drop_in_place(0, 0).unwrap_or_else(|reason| {
                        panic!("a retired guest slot page refused removal: {reason:?}")
                    });
                }
                let region_index = chunk_index * REGIONS_PER_CHUNK + region_in_chunk;
                assert!(
                    directory.write_at(region_index * 8, &[0; 8]),
                    "a retired EPT refused region removal"
                );
                region.drop_in_place(0, 0).unwrap_or_else(|reason| {
                    panic!("a retired guest region refused removal: {reason:?}")
                });
            }
            chunk.drop_in_place(0, 0).unwrap_or_else(|reason| {
                panic!("a retired guest chunk refused removal: {reason:?}")
            });
        }
        self.0.drop_in_place(0, 0).unwrap_or_else(|reason| {
            panic!("a retired guest directory refused removal: {reason:?}")
        });
    }
}

enum Leaf<'frame> {
    Executable(&'frame SealedFrame),
    Writable(&'frame ArenaFrame),
}

struct ActiveEpt(Option<Ept>);

impl ActiveEpt {
    fn new(ept: Ept) -> Self {
        Self(Some(ept))
    }

    fn retire(mut self, eptp: u64) -> Result<Ept, Failure> {
        invept(eptp)?;
        self.0.take().ok_or(Failure::InvalidEptState)
    }

    fn retire_quiescent(mut self) -> Result<Ept, Failure> {
        self.0.take().ok_or(Failure::InvalidEptState)
    }

    fn data_byte(&self) -> Result<u8, Failure> {
        let ept = self.0.as_ref().ok_or(Failure::InvalidEptState)?;
        let mut value = [0];
        ept.pages
            .read_writable(GUEST_DATA_GPA, 0, &mut value)
            .then_some(value[0])
            .ok_or(Failure::GuestDataUnreadable)
    }

    fn resumed_word(&self) -> Result<u16, Failure> {
        let ept = self.0.as_ref().ok_or(Failure::InvalidEptState)?;
        let mut value = [0; 2];
        ept.pages
            .read_writable(GUEST_DATA_GPA, 2, &mut value)
            .then_some(u16::from_le_bytes(value))
            .ok_or(Failure::GuestDataUnreadable)
    }

    fn guest_control(&self) -> Result<u16, Failure> {
        let ept = self.0.as_ref().ok_or(Failure::InvalidEptState)?;
        let mut value = [0; 2];
        ept.pages
            .read_writable(GUEST_DATA_GPA, 4, &mut value)
            .then_some(u16::from_le_bytes(value))
            .ok_or(Failure::GuestDataUnreadable)
    }

    fn sparse_bytes(&self) -> Result<[u8; 2], Failure> {
        let ept = self.0.as_ref().ok_or(Failure::InvalidEptState)?;
        let mut value = [0; 2];
        ept.pages
            .read_writable(GUEST_SPARSE_GPA, 0, &mut value)
            .then_some(value)
            .ok_or(Failure::GuestDataUnreadable)
    }

    fn generated_bytes(&self) -> Result<[u8; 3], Failure> {
        let ept = self.0.as_ref().ok_or(Failure::InvalidEptState)?;
        let mut value = [0; 3];
        ept.pages
            .read_writable(GUEST_GENERATED_GPA, 0, &mut value)
            .then_some(value)
            .ok_or(Failure::GuestDataUnreadable)
    }

    fn high_word(&self) -> Result<u64, Failure> {
        let ept = self.0.as_ref().ok_or(Failure::InvalidEptState)?;
        let mut value = [0; 8];
        ept.pages
            .read_writable(EPT_REGION_BYTES, 0, &mut value)
            .then_some(u64::from_le_bytes(value))
            .ok_or(Failure::GuestDataUnreadable)
    }

    fn revoke_generated(&mut self, eptp: u64) -> Result<(), Failure> {
        let ept = self.0.as_mut().ok_or(Failure::InvalidEptState)?;
        ept.pages.revoke_writable(GUEST_GENERATED_GPA, eptp)
    }

    fn seal_generated(&mut self, context: &mut ThreadContext) -> Result<(), Failure> {
        let ept = self.0.as_mut().ok_or(Failure::InvalidEptState)?;
        ept.pages.seal_revoked(GUEST_GENERATED_GPA, context)
    }
}

impl Drop for ActiveEpt {
    fn drop(&mut self) {
        if let Some(ept) = self.0.take() {
            core::mem::forget(ept);
        }
    }
}

impl UnsealedPages {
    fn new(context: &mut ThreadContext, arena: ArenaId) -> Result<Self, Failure> {
        let mut earmark = pool::earmark(context, arena, 8).map_err(|_| Failure::NoMemory)?;
        let mut take = |kind| earmark.take(kind).ok_or(Failure::NoMemory);
        let vmxon = take(FrameKind::ArenaData)?;
        let vmcs = take(FrameKind::ArenaData)?;
        let ept = UnsealedEpt::new(
            take(FrameKind::Table)?,
            take(FrameKind::Table)?,
            take(FrameKind::Table)?,
            take(FrameKind::Table)?,
            take(FrameKind::ArenaData)?,
            take(FrameKind::ArenaData)?,
        )?;
        Ok(Self { vmxon, vmcs, ept })
    }

    fn seal(
        self,
        context: &mut ThreadContext,
        extended: ArenaFrame,
        metadata: [ArenaFrame; 4],
        sparse: ArenaFrame,
        generated: ArenaFrame,
        extras: &mut Earmark,
    ) -> Result<Pages, Failure> {
        Ok(Pages {
            vmxon: self.vmxon,
            vmcs: self.vmcs,
            ept: Some(
                self.ept
                    .seal(context, metadata, sparse, generated, extras)?,
            ),
            extended: ExtendedState {
                frame: extended,
                phase: ExtendedPhase::Uninitialized,
            },
        })
    }
}

impl Pages {
    fn prepare(&mut self, revision: u32) -> Result<u64, Failure> {
        if !self.vmxon.write_at(0, &revision.to_le_bytes())
            || !self.vmcs.write_at(0, &revision.to_le_bytes())
        {
            return Err(Failure::NoMemory);
        }
        self.ept
            .as_ref()
            .map(Ept::address)
            .ok_or(Failure::InvalidEptState)
    }

    fn activate_ept(&mut self) -> Result<ActiveEpt, Failure> {
        Ok(ActiveEpt::new(
            self.ept.take().ok_or(Failure::InvalidEptState)?,
        ))
    }

    fn retire(mut self, context: &mut ThreadContext) {
        if let Some(ept) = self.ept.take() {
            ept.retire(context);
        }
    }
}

impl UnsealedEpt {
    fn new(
        mut pml4: ArenaFrame,
        mut pdpt: ArenaFrame,
        mut directory: ArenaFrame,
        table: ArenaFrame,
        mut guest: ArenaFrame,
        mut data: ArenaFrame,
    ) -> Result<Self, Failure> {
        let mut gdt = [0; 40];
        gdt[8..16].copy_from_slice(&0x00af_9b00_0000_ffffu64.to_le_bytes());
        gdt[16..24].copy_from_slice(&0x00cf_9300_0000_ffffu64.to_le_bytes());
        gdt[24..32].copy_from_slice(&0x0000_8b00_1100_0067u64.to_le_bytes());
        if !pml4.write_at(0, &(pdpt.address().get() | 7).to_le_bytes())
            || !pdpt.write_at(0, &(directory.address().get() | 7).to_le_bytes())
            || !directory.write_at(0, &(table.address().get() | 7).to_le_bytes())
            || !guest.write_at(
                0,
                &[
                    0xc6,
                    0x06,
                    0x00,
                    0x10,
                    GUEST_DATA_VALUE,
                    0xc6,
                    0x06,
                    0x00,
                    0xf0,
                    GUEST_SPARSE_FIRST,
                    0xb8,
                    0x34,
                    0x12,
                    0xbb,
                    0x78,
                    0x56,
                    0xb9,
                    0xbc,
                    0x9a,
                    0xba,
                    0xf0,
                    0xde,
                    0xbe,
                    0x21,
                    0x43,
                    0xbf,
                    0x65,
                    0x87,
                    0xbd,
                    0xa9,
                    0xcb,
                    0xd9,
                    0x2e,
                    0x06,
                    0x10,
                    0x0f,
                    0x01,
                    0xc1,
                    0xc6,
                    0x06,
                    0x01,
                    0xf0,
                    GUEST_SPARSE_RESUMED,
                    0xd9,
                    0x3e,
                    0x04,
                    0x10,
                    0x89,
                    0x1e,
                    0x02,
                    0x10,
                    0x0f,
                    0x01,
                    0xc1,
                    0xc6,
                    0x06,
                    0x00,
                    0x20,
                    0x0f,
                    0xc6,
                    0x06,
                    0x01,
                    0x20,
                    0x01,
                    0xc6,
                    0x06,
                    0x02,
                    0x20,
                    0xc1,
                    0xea,
                    0x00,
                    0x20,
                    0x00,
                    0x00,
                ],
            )
            || !guest.write_at(
                GUEST_LONG_RIP as usize,
                &[
                    0x48, 0xb8, 0x88, 0x77, 0x66, 0x55, 0x44, 0x33, 0x22, 0x11, 0x48, 0x89, 0x04,
                    0x25, 0x00, 0x00, 0x20, 0x00, 0x48, 0x8b, 0x1c, 0x25, 0x00, 0x00, 0x20, 0x00,
                    0x0f, 0x01, 0xc1,
                ],
            )
            || !guest.write_at(GUEST_GDT_GVA as usize, &gdt)
            || !data.write_at(6, &0x0b7fu16.to_le_bytes())
            || !data.write_at(0x100, &[0; 104])
        {
            return Err(Failure::NoMemory);
        }
        Ok(Self {
            pml4,
            pdpt,
            directory,
            table,
            guest,
            data,
        })
    }

    fn seal(
        self,
        context: &mut ThreadContext,
        metadata: [ArenaFrame; 4],
        sparse: ArenaFrame,
        generated: ArenaFrame,
        extras: &mut Earmark,
    ) -> Result<Ept, Failure> {
        let Self {
            pml4,
            pdpt,
            mut directory,
            table,
            guest,
            data,
        } = self;
        let mut flush = Flush::none();
        let sealed = ArenaFrame::seal_batch(
            [Some(guest), None, None, None, None, None, None, None],
            &mut flush,
        );
        flush.wait(context);
        let guest = sealed
            .into_iter()
            .next()
            .flatten()
            .unwrap_or_else(|| panic!("the guest code frame did not seal"))
            .finish()
            .unwrap_or_else(|_| panic!("the guest code frame seal did not flush"));
        let mut pages = GuestPageSet::new(metadata, table);
        let mapping = (|| {
            pages.map_guest(context, &mut directory, 0, GuestPage::Executable(guest))?;
            pages.map_guest(
                context,
                &mut directory,
                GUEST_DATA_GPA,
                GuestPage::Writable(data),
            )?;
            pages.map_guest(
                context,
                &mut directory,
                GUEST_SPARSE_GPA,
                GuestPage::Writable(sparse),
            )?;
            pages.map_guest(
                context,
                &mut directory,
                GUEST_GENERATED_GPA,
                GuestPage::Writable(generated),
            )?;
            for page in 0..11u64 {
                let frame = extras
                    .take(FrameKind::ArenaData)
                    .unwrap_or_else(|| panic!("guest page witness outran its reservation"));
                pages.map_guest(
                    context,
                    &mut directory,
                    0x10000 + page * EPT_PAGE_BYTES,
                    GuestPage::Writable(frame),
                )?;
            }
            for gpa in [0x40000, EPT_REGION_BYTES] {
                let frame = extras
                    .take(FrameKind::ArenaData)
                    .unwrap_or_else(|| panic!("guest page witness outran its reservation"));
                pages.map_guest(context, &mut directory, gpa, GuestPage::Writable(frame))?;
            }
            let mut guest_pml4 = extras
                .take(FrameKind::ArenaData)
                .unwrap_or_else(|| panic!("guest paging outran its reservation"));
            let mut guest_pdpt = extras
                .take(FrameKind::ArenaData)
                .unwrap_or_else(|| panic!("guest paging outran its reservation"));
            let mut guest_pd = extras
                .take(FrameKind::ArenaData)
                .unwrap_or_else(|| panic!("guest paging outran its reservation"));
            let mut guest_low_pt = extras
                .take(FrameKind::ArenaData)
                .unwrap_or_else(|| panic!("guest paging outran its reservation"));
            let mut guest_high_pt = extras
                .take(FrameKind::ArenaData)
                .unwrap_or_else(|| panic!("guest paging outran its reservation"));
            if !guest_pml4.write_at(0, &(GUEST_PDPT_GPA | 3).to_le_bytes())
                || !guest_pdpt.write_at(0, &(GUEST_PD_GPA | 3).to_le_bytes())
                || !guest_pd.write_at(0, &(GUEST_LOW_PT_GPA | 3).to_le_bytes())
                || !guest_pd.write_at(8, &(GUEST_HIGH_PT_GPA | 3).to_le_bytes())
                || !guest_low_pt.write_at(0, &(1u64).to_le_bytes())
                || !guest_low_pt.write_at(8, &(GUEST_DATA_GPA | 3).to_le_bytes())
                || !guest_high_pt.write_at(0, &(EPT_REGION_BYTES | 3).to_le_bytes())
            {
                return Err((Failure::NoMemory, GuestPage::Writable(guest_pml4)));
            }
            for (gpa, frame) in [
                (GUEST_PML4_GPA, guest_pml4),
                (GUEST_PDPT_GPA, guest_pdpt),
                (GUEST_PD_GPA, guest_pd),
                (GUEST_LOW_PT_GPA, guest_low_pt),
                (GUEST_HIGH_PT_GPA, guest_high_pt),
            ] {
                pages.map_guest(context, &mut directory, gpa, GuestPage::Writable(frame))?;
            }
            Ok(())
        })();
        if let Err((reason, rejected)) = mapping {
            let mut flush = Flush::none();
            rejected.retire(&mut flush);
            pages.retire(&mut directory, &mut flush);
            drop((pml4, pdpt, directory));
            flush.wait(context);
            return Err(reason);
        }
        Ok(Ept {
            pml4,
            pdpt,
            directory,
            pages,
        })
    }
}

impl Ept {
    fn address(&self) -> u64 {
        self.pml4.address().get() | 6 | (3 << 3)
    }

    fn retire(self, context: &mut ThreadContext) {
        let Self {
            pml4,
            pdpt,
            mut directory,
            pages,
        } = self;
        let mut flush = Flush::none();
        pages.retire(&mut directory, &mut flush);
        drop((pml4, pdpt, directory));
        flush.wait(context);
    }
}

fn map_leaf(table: &mut ArenaFrame, gpa: u64, leaf: Leaf<'_>) -> Result<(), Failure> {
    if !gpa.is_multiple_of(EPT_PAGE_BYTES) || gpa >= EPT_GUEST_BYTES {
        return Err(Failure::InvalidGuestAddress(gpa));
    }
    let offset = (gpa / EPT_PAGE_BYTES % EPT_LEAVES) as usize * 8;
    let mut previous = [0; 8];
    if !table.read_at(offset, &mut previous) {
        return Err(Failure::NoMemory);
    }
    if previous != [0; 8] {
        return Err(Failure::DuplicateGuestAddress(gpa));
    }
    let (address, permissions) = match leaf {
        Leaf::Executable(frame) => (frame.address().get(), 5),
        Leaf::Writable(frame) => (frame.address().get(), 3),
    };
    table
        .write_at(offset, &(address | permissions | (6 << 3)).to_le_bytes())
        .then_some(())
        .ok_or(Failure::NoMemory)
}

struct Capabilities {
    revision: u32,
    pin: u32,
    primary: u32,
    secondary: u32,
    exit: u32,
    entry: u32,
    long_entry: u32,
}

impl Capabilities {
    fn read(cr0: u64, cr4: u64) -> Result<Self, Failure> {
        if __cpuid_count(1, 0).ecx & (1 << 5) == 0 {
            return Err(Failure::Unsupported("VMX CPUID"));
        }
        if msr::read(FEATURE_CONTROL) & 5 != 5 {
            return Err(Failure::Unsupported("locked VMX outside SMX"));
        }
        let basic = msr::read(VMX_BASIC);
        let revision = basic as u32;
        let bytes = (basic >> 32) & 0x1fff;
        let memory_type = (basic >> 50) & 0xf;
        if revision & (1 << 31) != 0 || bytes == 0 || bytes > 4096 || memory_type != 6 {
            return Err(Failure::Unsupported("4 KiB write-back VMX regions"));
        }
        if basic & (1 << 48) != 0 {
            return Err(Failure::Unsupported("64-bit VMX region addresses"));
        }
        let fixed = |value: u64, minimum: u32, maximum: u32| {
            value & msr::read(minimum) == msr::read(minimum) && value & !msr::read(maximum) == 0
        };
        if !fixed(cr0, VMX_CR0_FIXED0, VMX_CR0_FIXED1)
            || !fixed(cr4 | VMXE, VMX_CR4_FIXED0, VMX_CR4_FIXED1)
        {
            return Err(Failure::Unsupported("host control-register fixed bits"));
        }
        let true_controls = basic & (1 << 55) != 0;
        let select = |old, newer| if true_controls { newer } else { old };
        let pin = control(
            select(VMX_PIN_CONTROLS, VMX_TRUE_PIN_CONTROLS),
            EXTERNAL_INTERRUPT_EXITING | NMI_EXITING,
        )?;
        let primary = control(
            select(VMX_PRIMARY_CONTROLS, VMX_TRUE_PRIMARY_CONTROLS),
            ACTIVATE_SECONDARY,
        )?;
        let secondary = control(VMX_SECONDARY_CONTROLS, ENABLE_EPT | UNRESTRICTED_GUEST)?;
        let ept = msr::read(VMX_EPT_CAPABILITIES);
        let required_ept = (1 << 6) | (1 << 14) | (1 << 20) | (1 << 25);
        if ept & required_ept != required_ept {
            return Err(Failure::Unsupported("four-level write-back EPT and INVEPT"));
        }
        let exit = control(
            select(VMX_EXIT_CONTROLS, VMX_TRUE_EXIT_CONTROLS),
            HOST_ADDRESS_SIZE | EXIT_LOAD_EFER,
        )?;
        let entry_msr = select(VMX_ENTRY_CONTROLS, VMX_TRUE_ENTRY_CONTROLS);
        let entry = control(entry_msr, ENTRY_LOAD_EFER)?;
        let long_entry = control(entry_msr, ENTRY_LOAD_EFER | ENTRY_IA32E_GUEST)?;
        if pin & !(EXTERNAL_INTERRUPT_EXITING | NMI_EXITING | PIN_DEFAULTS) != 0
            || primary & !(ACTIVATE_SECONDARY | PRIMARY_DEFAULTS) != 0
            || secondary != ENABLE_EPT | UNRESTRICTED_GUEST
            || exit & !(HOST_ADDRESS_SIZE | EXIT_LOAD_EFER | EXIT_DEFAULTS) != 0
            || entry & !(ENTRY_LOAD_EFER | ENTRY_DEFAULTS) != 0
            || long_entry & !(ENTRY_LOAD_EFER | ENTRY_IA32E_GUEST | ENTRY_DEFAULTS) != 0
        {
            return Err(Failure::Unsupported("unhandled mandatory VMX controls"));
        }
        Ok(Self {
            revision,
            pin,
            primary,
            secondary,
            exit,
            entry,
            long_entry,
        })
    }
}

fn control(msr_index: u32, desired: u32) -> Result<u32, Failure> {
    let allowed = msr::read(msr_index);
    let mandatory = allowed as u32;
    let permitted = (allowed >> 32) as u32;
    if desired & !permitted != 0 || mandatory & !permitted != 0 {
        return Err(Failure::Unsupported("requested VMX control"));
    }
    Ok(desired | mandatory)
}

fn cr0() -> u64 {
    let value: u64;
    // SAFETY: reading a control register in ring 0 has no side effect.
    unsafe {
        asm!("mov {value}, cr0", value = out(reg) value, options(nomem, nostack, preserves_flags));
    };
    value
}

fn cr4() -> u64 {
    let value: u64;
    // SAFETY: reading a control register in ring 0 has no side effect.
    unsafe {
        asm!("mov {value}, cr4", value = out(reg) value, options(nomem, nostack, preserves_flags));
    };
    value
}

fn x87_control() -> u16 {
    let mut value = 0;
    // SAFETY: this instruction writes the current x87 control word to the live stack slot.
    unsafe {
        asm!(
            "fnstcw word ptr [{value}]",
            value = in(reg) &mut value,
            options(nostack, preserves_flags),
        );
    }
    value
}

fn write_cr4(value: u64) {
    // SAFETY: the caller checked the VMX fixed bits and preserves every old CR4 bit except VMXE.
    unsafe { asm!("mov cr4, {value}", value = in(reg) value, options(nostack, preserves_flags)) };
}

fn vmxon(address: u64) -> Result<(), Failure> {
    let failed: u8;
    // SAFETY: the caller owns a page-aligned VMXON region with the enumerated revision, has
    // enabled CR4.VMXE on this processor, and retains that region until VMXOFF.
    unsafe {
        asm!(
            "vmxon [{pointer}]",
            "setbe {failed}",
            pointer = in(reg) &address,
            failed = lateout(reg_byte) failed,
            options(nostack),
        );
    }
    (failed == 0)
        .then_some(())
        .ok_or(Failure::Instruction("VMXON", u64::from(failed)))
}

fn vmclear(address: u64) -> Result<(), Failure> {
    let failed: u8;
    // SAFETY: the page is a live VMCS region held by the caller throughout VMX operation.
    unsafe {
        asm!(
            "vmclear [{pointer}]",
            "setbe {failed}",
            pointer = in(reg) &address,
            failed = lateout(reg_byte) failed,
            options(nostack),
        );
    }
    (failed == 0)
        .then_some(())
        .ok_or(Failure::Instruction("VMCLEAR", u64::from(failed)))
}

fn vmptrld(address: u64) -> Result<(), Failure> {
    let failed: u8;
    // SAFETY: the page is a cleared VMCS region held by the caller on this processor.
    unsafe {
        asm!(
            "vmptrld [{pointer}]",
            "setbe {failed}",
            pointer = in(reg) &address,
            failed = lateout(reg_byte) failed,
            options(nostack),
        );
    }
    (failed == 0)
        .then_some(())
        .ok_or(Failure::Instruction("VMPTRLD", u64::from(failed)))
}

fn vmwrite(field: u64, value: u64) -> Result<(), Failure> {
    let failed: u8;
    // SAFETY: a VMCS is current on this processor and each caller uses a defined writable field.
    unsafe {
        asm!(
            "vmwrite {value}, {field}",
            "setbe {failed}",
            value = in(reg) value,
            field = in(reg) field,
            failed = lateout(reg_byte) failed,
            options(nostack),
        );
    }
    (failed == 0).then_some(()).ok_or(Failure::Vmwrite(field))
}

fn vmread(field: u64) -> Result<u64, Failure> {
    let value: u64;
    let failed: u8;
    // SAFETY: a VMCS is current on this processor and the caller names a defined readable field.
    unsafe {
        asm!(
            "vmread {value}, {field}",
            "setbe {failed}",
            value = lateout(reg) value,
            field = in(reg) field,
            failed = lateout(reg_byte) failed,
            options(nostack),
        );
    }
    (failed == 0)
        .then_some(value)
        .ok_or(Failure::Instruction("VMREAD", field))
}

fn invept(eptp: u64) -> Result<(), Failure> {
    let descriptor = [eptp, 0u64];
    let failed: u8;
    // SAFETY: single-context INVEPT was enumerated and this descriptor names the EPT root that
    // remains allocated until the invalidation completes.
    unsafe {
        asm!(
            "invept {kind}, [{descriptor}]",
            "setbe {failed}",
            kind = in(reg) 1u64,
            descriptor = in(reg) &descriptor,
            failed = lateout(reg_byte) failed,
            options(nostack),
        );
    }
    (failed == 0)
        .then_some(())
        .ok_or(Failure::Instruction("INVEPT", u64::from(failed)))
}

fn vmxoff() {
    // SAFETY: VMXON succeeded on this same processor and interrupts have remained disabled.
    unsafe { asm!("vmxoff", options(nostack)) };
}

fn write_guest() -> Result<(), Failure> {
    let guest_cr4 = msr::read(VMX_CR4_FIXED0);
    if guest_cr4 & CR4_OSXSAVE != 0 {
        return Err(Failure::Unsupported("guest CR4.OSXSAVE isolation"));
    }
    for index in 0..8 {
        let access = match index {
            1 => 0x9b,
            6 => 1 << 16,
            7 => 0x8b,
            _ => 0x93,
        };
        vmwrite(0x800 + 2 * index, 0)?;
        vmwrite(0x4800 + 2 * index, if index == 6 { 0 } else { 0xffff })?;
        vmwrite(0x4814 + 2 * index, access)?;
        vmwrite(0x6806 + 2 * index, 0)?;
    }
    for (field, value) in [
        (0x2800, u64::MAX),
        (0x2802, 0),
        (0x2806, 0),
        (0x4810, 0xffff),
        (0x4812, 0xffff),
        (0x4824, 0),
        (0x4826, 0),
        (0x482a, 0),
        (0x6800, msr::read(VMX_CR0_FIXED0) & !((1 << 0) | (1 << 31))),
        (0x6802, 0),
        (0x6804, guest_cr4),
        (0x6816, 0),
        (0x6818, 0),
        (0x681a, 0x400),
        (0x681c, 0x800),
        (0x681e, 0),
        (0x6820, 2),
        (0x6822, 0),
        (0x6824, 0),
        (0x6826, 0),
    ] {
        vmwrite(field, value)?;
    }
    Ok(())
}

fn write_long_guest() -> Result<(), Failure> {
    let guest_cr0 = msr::read(VMX_CR0_FIXED0) | CR0_PE | CR0_PG;
    let guest_cr4 = msr::read(VMX_CR4_FIXED0) | CR4_PAE;
    if guest_cr0 & !msr::read(VMX_CR0_FIXED1) != 0
        || guest_cr4 & !msr::read(VMX_CR4_FIXED1) != 0
        || guest_cr4 & CR4_OSXSAVE != 0
    {
        return Err(Failure::Unsupported("long-mode guest control registers"));
    }
    for (index, (selector, limit, access, base)) in [
        (0x10, u32::MAX, 0xc093, 0),
        (0x08, u32::MAX, 0xa09b, 0),
        (0x10, u32::MAX, 0xc093, 0),
        (0x10, u32::MAX, 0xc093, 0),
        (0x10, u32::MAX, 0xc093, 0),
        (0x10, u32::MAX, 0xc093, 0),
        (0, 0, 1 << 16, 0),
        (0x18, 0x67, 0x8b, GUEST_TSS_GVA),
    ]
    .into_iter()
    .enumerate()
    {
        vmwrite(0x800 + 2 * index as u64, selector)?;
        vmwrite(0x4800 + 2 * index as u64, u64::from(limit))?;
        vmwrite(0x4814 + 2 * index as u64, access)?;
        vmwrite(0x6806 + 2 * index as u64, base)?;
    }
    for (field, value) in [
        (0x2806, EFER_LME_LMA),
        (0x4810, 39),
        (0x4812, 0),
        (0x6800, guest_cr0),
        (0x6802, GUEST_PML4_GPA),
        (0x6804, guest_cr4),
        (0x6816, GUEST_GDT_GVA),
        (0x6818, 0),
        (0x681c, 0x1800),
        (GUEST_RIP, GUEST_LONG_RIP),
        (0x6820, 2),
    ] {
        vmwrite(field, value)?;
    }
    Ok(())
}

fn write_host(host_cr0: u64, host_cr4: u64) -> Result<(u16, u16), Failure> {
    let mut gdt = TablePointer::empty();
    let mut idt = TablePointer::empty();
    let (cs, ss, tr, fs, gs, ds, es): (u16, u16, u16, u16, u16, u16, u16);
    // SAFETY: these instructions read this processor's live descriptor tables and selectors.
    unsafe {
        asm!(
            "sgdt [{gdt}]",
            "sidt [{idt}]",
            "mov {cs:x}, cs",
            "mov {ss:x}, ss",
            "str {tr:x}",
            "mov {fs:x}, fs",
            "mov {gs:x}, gs",
            "mov {ds:x}, ds",
            "mov {es:x}, es",
            gdt = in(reg) &mut gdt,
            idt = in(reg) &mut idt,
            cs = out(reg) cs,
            ss = out(reg) ss,
            tr = out(reg) tr,
            fs = out(reg) fs,
            gs = out(reg) gs,
            ds = out(reg) ds,
            es = out(reg) es,
            options(nostack),
        );
    }
    if cs & 7 != 0 || ss & 7 != 0 || tr & 7 != 0 || fs != 0 || gs != 0 {
        return Err(Failure::Unsupported("host segment selectors"));
    }
    for (field, value) in [
        (0xc00, 0),
        (0xc02, u64::from(cs)),
        (0xc04, u64::from(ss)),
        (0xc06, 0),
        (0xc08, 0),
        (0xc0a, 0),
        (0xc0c, u64::from(tr)),
        (0x2c02, msr::read(IA32_EFER)),
        (0x4c00, msr::read(IA32_SYSENTER_CS)),
        (0x6c00, host_cr0),
        (0x6c02, super::cpu::page_table_register()),
        (0x6c04, host_cr4),
        (0x6c06, msr::read(IA32_FS_BASE)),
        (0x6c08, msr::read(IA32_GS_BASE)),
        (0x6c0a, segment::current_task_state_base()),
        (0x6c0c, gdt.base()),
        (0x6c0e, idt.base()),
        (0x6c10, msr::read(IA32_SYSENTER_ESP)),
        (0x6c12, msr::read(IA32_SYSENTER_EIP)),
    ] {
        vmwrite(field, value)?;
    }
    Ok((ds, es))
}

fn write_controls(capabilities: &Capabilities, eptp: u64) -> Result<(), Failure> {
    for (field, value) in [
        (0x201a, eptp),
        (0x4000, u64::from(capabilities.pin)),
        (0x4002, u64::from(capabilities.primary)),
        (0x4004, 0),
        (0x4006, 0),
        (0x4008, 0),
        (0x400a, 0),
        (0x400c, u64::from(capabilities.exit)),
        (0x400e, 0),
        (0x4010, 0),
        (0x4012, u64::from(capabilities.entry)),
        (0x4014, 0),
        (0x4016, 0),
        (0x4018, 0),
        (0x401a, 0),
        (0x401e, u64::from(capabilities.secondary)),
        (0x6000, 0),
        (0x6002, CR4_OSXSAVE),
        (0x6004, 0),
        (0x6006, 0),
    ] {
        vmwrite(field, value)?;
    }
    Ok(())
}

fn enter(
    resume: bool,
    guest: &mut GuestRegisters,
    extended: &mut ExtendedState,
) -> Result<bool, Failure> {
    vmwrite(0x681c, guest.rsp)?;
    extended.enter();
    let failed: u64;
    // SAFETY: the current VMCS has checked guest, host and control state. The host stack holds
    // the guest-state pointer until VM exit, and every host callee-saved register is restored.
    unsafe {
        asm!(
            "push rbx",
            "push rbp",
            "push r12",
            "push r13",
            "push r14",
            "push r15",
            "push rsi",
            "push rdi",
            "mov rax, rsp",
            "mov r8, 0x6c14",
            "vmwrite rax, r8",
            "jbe 3f",
            "lea rax, [rip + 2f]",
            "mov r8, 0x6c16",
            "vmwrite rax, r8",
            "jbe 3f",
            "mov rax, [rsp]",
            "mov rbx, [rax + {rbx}]",
            "mov rcx, [rax + {rcx}]",
            "mov rdx, [rax + {rdx}]",
            "mov rsi, [rax + {rsi}]",
            "mov rdi, [rax + {rdi}]",
            "mov rbp, [rax + {rbp}]",
            "mov r8, [rax + {r8}]",
            "mov r9, [rax + {r9}]",
            "mov r10, [rax + {r10}]",
            "mov r11, [rax + {r11}]",
            "mov r12, [rax + {r12}]",
            "mov r13, [rax + {r13}]",
            "mov r14, [rax + {r14}]",
            "mov r15, [rax + {r15}]",
            "mov rax, [rax + {rax}]",
            "cmp qword ptr [rsp + 8], 0",
            "jnz 5f",
            "vmlaunch",
            "jmp 3f",
            "5:",
            "vmresume",
            "3:",
            "mov rax, 1",
            "jmp 4f",
            "2:",
            "push rax",
            "mov rax, [rsp + 8]",
            "mov [rax + {rbx}], rbx",
            "mov [rax + {rcx}], rcx",
            "mov [rax + {rdx}], rdx",
            "mov [rax + {rsi}], rsi",
            "mov [rax + {rdi}], rdi",
            "mov [rax + {rbp}], rbp",
            "mov [rax + {r8}], r8",
            "mov [rax + {r9}], r9",
            "mov [rax + {r10}], r10",
            "mov [rax + {r11}], r11",
            "mov [rax + {r12}], r12",
            "mov [rax + {r13}], r13",
            "mov [rax + {r14}], r14",
            "mov [rax + {r15}], r15",
            "mov rdx, [rsp]",
            "mov [rax + {rax}], rdx",
            "add rsp, 8",
            "xor rax, rax",
            "4:",
            "add rsp, 16",
            "pop r15",
            "pop r14",
            "pop r13",
            "pop r12",
            "pop rbp",
            "pop rbx",
            rax = const core::mem::offset_of!(GuestRegisters, rax),
            rbx = const core::mem::offset_of!(GuestRegisters, rbx),
            rcx = const core::mem::offset_of!(GuestRegisters, rcx),
            rdx = const core::mem::offset_of!(GuestRegisters, rdx),
            rsi = const core::mem::offset_of!(GuestRegisters, rsi),
            rdi = const core::mem::offset_of!(GuestRegisters, rdi),
            rbp = const core::mem::offset_of!(GuestRegisters, rbp),
            r8 = const core::mem::offset_of!(GuestRegisters, r8),
            r9 = const core::mem::offset_of!(GuestRegisters, r9),
            r10 = const core::mem::offset_of!(GuestRegisters, r10),
            r11 = const core::mem::offset_of!(GuestRegisters, r11),
            r12 = const core::mem::offset_of!(GuestRegisters, r12),
            r13 = const core::mem::offset_of!(GuestRegisters, r13),
            r14 = const core::mem::offset_of!(GuestRegisters, r14),
            r15 = const core::mem::offset_of!(GuestRegisters, r15),
            inout("rdi") guest as *mut GuestRegisters => _,
            inout("rsi") u64::from(resume) => _,
            lateout("rax") failed,
            out("rcx") _,
            out("rdx") _,
            out("r8") _,
            out("r9") _,
            out("r10") _,
            out("r11") _,
        );
    }
    extended.leave(failed == 0);
    if failed == 0 {
        guest.rsp = vmread(0x681c)?;
    }
    Ok(failed == 0)
}

fn expect_vmcall(expected_rip: u64) -> Result<u64, Failure> {
    let reason = vmread(0x4402)?;
    if reason != EXPECTED_EXIT {
        return Err(Failure::UnexpectedExit(reason));
    }
    let actual = vmread(GUEST_RIP)?;
    if actual != expected_rip {
        return Err(Failure::UnexpectedGuestRip {
            expected: expected_rip,
            actual,
        });
    }
    let length = vmread(EXIT_INSTRUCTION_LENGTH)?;
    if length != 3 {
        return Err(Failure::UnexpectedInstructionLength(length));
    }
    Ok(actual + length)
}

fn restore_data_selectors(ds: u16, es: u16) {
    // SAFETY: both selectors were loaded on this processor before VM entry, so restoring them
    // after VMXOFF returns the thread's segment state to its prior value.
    unsafe {
        asm!(
            "mov ds, {ds:x}",
            "mov es, {es:x}",
            ds = in(reg) ds,
            es = in(reg) es,
            options(nostack, preserves_flags),
        );
    }
}

struct VmHost {
    cr0: u64,
    cr4: u64,
    eptp: u64,
}

struct VmStatus {
    live: bool,
    quiescent: bool,
    loaded: bool,
    selectors: Option<(u16, u16)>,
}

fn enter_until_non_interrupt(
    pages: &mut Pages,
    exclusion: &mut interrupt::InterruptState,
    host: &VmHost,
    status: &mut VmStatus,
    guest: &mut GuestRegisters,
    resume: bool,
) -> Result<usize, Failure> {
    let mut resume = resume;
    let mut external_exits = 0;
    for _ in 0..=MAX_EXTERNAL_EXITS {
        if !enter(resume, guest, &mut pages.extended)? {
            return Err(Failure::Instruction(
                if resume { "VMRESUME" } else { "VMLAUNCH" },
                vmread(0x4400)?,
            ));
        }
        match vmread(0x4402)? {
            EXTERNAL_INTERRUPT_EXIT => {
                external_exits += 1;
                vmclear(pages.vmcs.address().get())?;
                status.loaded = false;
                invept(host.eptp)?;
                vmxoff();
                status.live = false;
                status.quiescent = true;
                write_cr4(host.cr4);
                if let Some((ds, es)) = status.selectors.take() {
                    restore_data_selectors(ds, es);
                }
                exclusion.wait_for_interrupt();
                write_cr4(host.cr4 | VMXE);
                if let Err(reason) = vmxon(pages.vmxon.address().get()) {
                    write_cr4(host.cr4);
                    return Err(reason);
                }
                status.live = true;
                vmptrld(pages.vmcs.address().get())?;
                status.loaded = true;
                status.selectors = Some(write_host(host.cr0, host.cr4 | VMXE)?);
                status.quiescent = false;
                resume = false;
            }
            EXCEPTION_OR_NMI_EXIT => {
                assert_ne!(
                    vmread(EXIT_INTERRUPTION_INFORMATION)? & INTERRUPT_INFORMATION_KIND,
                    NMI_INTERRUPTION_INFORMATION,
                    "NMI arrived during VMX guest execution"
                );
                return Ok(external_exits);
            }
            _ => return Ok(external_exits),
        }
    }
    Err(Failure::ExternalInterruptBudget)
}

fn request_smoke_interrupt() -> Result<(), Failure> {
    percpu::send_reschedule(percpu::processor());
    for _ in 0..MAX_PENDING_POLLS {
        if apic::reschedule_pending() {
            return Ok(());
        }
        core::hint::spin_loop();
    }
    Err(Failure::ExternalInterruptNotPending)
}

fn smoke(mut pages: Pages, context: &mut ThreadContext) -> Result<(), Failure> {
    let mut exclusion = Some(interrupt::disable());
    let before_cr4 = cr4();
    let before_cr0 = cr0();
    let mut retain_pages = false;
    let result = (|| {
        if !xstate::user_state_is_isolated() {
            return Err(Failure::Unsupported("host XSTATE policy"));
        }
        let host_control = x87_control();
        pages.extended.prepare();
        let capabilities = Capabilities::read(before_cr0, before_cr4)?;
        let eptp = pages.prepare(capabilities.revision)?;
        write_cr4(before_cr4 | VMXE);
        let vmxon_result = vmxon(pages.vmxon.address().get());
        if vmxon_result.is_err() {
            write_cr4(before_cr4);
            return vmxon_result;
        }
        let host = VmHost {
            cr0: before_cr0,
            cr4: before_cr4,
            eptp,
        };
        let mut status = VmStatus {
            live: true,
            quiescent: false,
            loaded: false,
            selectors: None,
        };
        let mut active_ept = None;
        let result = (|| {
            vmclear(pages.vmcs.address().get())?;
            vmptrld(pages.vmcs.address().get())?;
            status.loaded = true;
            write_controls(&capabilities, eptp)?;
            write_guest()?;
            status.selectors = Some(write_host(before_cr0, before_cr4 | VMXE)?);
            active_ept = Some(pages.activate_ept()?);
            let mut guest = GuestRegisters::initial();
            request_smoke_interrupt()?;
            let external_exits = enter_until_non_interrupt(
                &mut pages,
                exclusion.as_mut().ok_or(Failure::InvalidEptState)?,
                &host,
                &mut status,
                &mut guest,
                false,
            )?;
            if external_exits == 0 {
                return Err(Failure::ExternalInterruptExitMissing);
            }
            if apic::reschedule_pending() || apic::reschedule_in_service() {
                return Err(Failure::NativeInterruptNotServiced);
            }
            let actual_host_control = x87_control();
            if actual_host_control != host_control {
                return Err(Failure::UnexpectedHostX87Control(actual_host_control));
            }
            guest.expect_smoke()?;
            vmwrite(GUEST_RIP, expect_vmcall(FIRST_VMCALL_RIP)?)?;
            enter_until_non_interrupt(
                &mut pages,
                exclusion.as_mut().ok_or(Failure::InvalidEptState)?,
                &host,
                &mut status,
                &mut guest,
                true,
            )?;
            let actual_host_control = x87_control();
            if actual_host_control != host_control {
                return Err(Failure::UnexpectedHostX87Control(actual_host_control));
            }
            guest.expect_smoke()?;
            vmwrite(GUEST_RIP, expect_vmcall(SECOND_VMCALL_RIP)?)?;
            let value = active_ept
                .as_ref()
                .ok_or(Failure::InvalidEptState)?
                .data_byte()?;
            if value != GUEST_DATA_VALUE {
                return Err(Failure::UnexpectedGuestData(value));
            }
            let value = active_ept
                .as_ref()
                .ok_or(Failure::InvalidEptState)?
                .resumed_word()?;
            if value != 0x5678 {
                return Err(Failure::UnexpectedGuestWord(value));
            }
            let control = active_ept
                .as_ref()
                .ok_or(Failure::InvalidEptState)?
                .guest_control()?;
            if control != 0x0b7f {
                return Err(Failure::UnexpectedGuestX87Control(control));
            }
            let [first, resumed] = active_ept
                .as_ref()
                .ok_or(Failure::InvalidEptState)?
                .sparse_bytes()?;
            if first != GUEST_SPARSE_FIRST || resumed != GUEST_SPARSE_RESUMED {
                return Err(Failure::UnexpectedGuestSparse(first, resumed));
            }
            enter_until_non_interrupt(
                &mut pages,
                exclusion.as_mut().ok_or(Failure::InvalidEptState)?,
                &host,
                &mut status,
                &mut guest,
                true,
            )?;
            guest.expect_smoke()?;
            let reason = vmread(0x4402)?;
            if reason != EPT_VIOLATION {
                return Err(Failure::UnexpectedExit(reason));
            }
            let qualification = vmread(EXIT_QUALIFICATION)?;
            let address = vmread(EXIT_GUEST_PHYSICAL_ADDRESS)?;
            if qualification & 7 != 4 || address != GUEST_GENERATED_GPA {
                return Err(Failure::UnexpectedEptViolation {
                    qualification,
                    address,
                });
            }
            let rip = vmread(GUEST_RIP)?;
            if rip != GUEST_GENERATED_GPA {
                return Err(Failure::UnexpectedGuestRip {
                    expected: GUEST_GENERATED_GPA,
                    actual: rip,
                });
            }
            let active = active_ept.as_mut().ok_or(Failure::InvalidEptState)?;
            if active.generated_bytes()? != [0x0f, 0x01, 0xc1] {
                return Err(Failure::UnexpectedGeneratedCode);
            }
            active.revoke_generated(eptp)?;
            vmclear(pages.vmcs.address().get())?;
            status.loaded = false;
            vmxoff();
            status.live = false;
            status.quiescent = true;
            write_cr4(before_cr4);
            if let Some((ds, es)) = status.selectors.take() {
                restore_data_selectors(ds, es);
            }
            exclusion
                .take()
                .unwrap_or_else(|| panic!("VMX exclusion vanished before the host flush"))
                .restore();
            active.seal_generated(context)?;
            exclusion = Some(interrupt::disable());
            write_cr4(before_cr4 | VMXE);
            if let Err(reason) = vmxon(pages.vmxon.address().get()) {
                write_cr4(before_cr4);
                return Err(reason);
            }
            status.live = true;
            vmptrld(pages.vmcs.address().get())?;
            status.loaded = true;
            status.selectors = Some(write_host(before_cr0, before_cr4 | VMXE)?);
            status.quiescent = false;
            enter_until_non_interrupt(
                &mut pages,
                exclusion.as_mut().ok_or(Failure::InvalidEptState)?,
                &host,
                &mut status,
                &mut guest,
                false,
            )?;
            guest.expect_smoke()?;
            expect_vmcall(GUEST_GENERATED_GPA)?;
            vmclear(pages.vmcs.address().get())?;
            status.loaded = false;
            vmptrld(pages.vmcs.address().get())?;
            status.loaded = true;
            vmwrite(0x4012, u64::from(capabilities.long_entry))?;
            write_long_guest()?;
            let mut long_guest = GuestRegisters {
                rsp: 0x1800,
                ..GuestRegisters::default()
            };
            enter_until_non_interrupt(
                &mut pages,
                exclusion.as_mut().ok_or(Failure::InvalidEptState)?,
                &host,
                &mut status,
                &mut long_guest,
                false,
            )?;
            expect_vmcall(GUEST_LONG_VMCALL_RIP)?;
            if long_guest.rax != GUEST_LONG_VALUE || long_guest.rbx != GUEST_LONG_VALUE {
                return Err(Failure::UnexpectedLongGuestValue(long_guest.rbx));
            }
            let value = active_ept
                .as_ref()
                .ok_or(Failure::InvalidEptState)?
                .high_word()?;
            if value != GUEST_LONG_VALUE {
                return Err(Failure::UnexpectedLongGuestValue(value));
            }
            let actual_host_control = x87_control();
            if actual_host_control != host_control {
                return Err(Failure::UnexpectedHostX87Control(actual_host_control));
            }
            Ok(())
        })();
        let clear_error = status
            .loaded
            .then(|| vmclear(pages.vmcs.address().get()).err())
            .flatten();
        let invalidation_error = active_ept.take().and_then(|active| {
            if clear_error.is_some() {
                let error = status.live.then(|| invept(eptp).err()).flatten();
                drop(active);
                error
            } else if !status.live && status.quiescent {
                match active.retire_quiescent() {
                    Ok(ept) => {
                        pages.ept = Some(ept);
                        None
                    }
                    Err(reason) => Some(reason),
                }
            } else {
                match active.retire(eptp) {
                    Ok(ept) => {
                        pages.ept = Some(ept);
                        None
                    }
                    Err(reason) => Some(reason),
                }
            }
        });
        if status.live {
            vmxoff();
            write_cr4(before_cr4);
        }
        if let Some((ds, es)) = status.selectors {
            restore_data_selectors(ds, es);
        }
        retain_pages = clear_error.is_some();
        match clear_error.or(invalidation_error) {
            Some(reason) => Err(reason),
            None => result,
        }
    })();
    if let Some(exclusion) = exclusion {
        exclusion.restore();
    }
    if retain_pages {
        core::mem::forget(pages);
    } else {
        pages.retire(context);
    }
    result
}
