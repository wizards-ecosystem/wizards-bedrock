use guest_cpu::control;
use native_abi::guest::{START_CODE, START_DATA, START_TABLE_LIMIT};

use super::Start;

pub(super) const HOST_SELECTORS: [u64; 7] = [0xc00, 0xc02, 0xc04, 0xc06, 0xc08, 0xc0a, 0xc0c];
pub(super) const HOST_EFER: u64 = 0x2c02;
pub(super) const HOST_SYSENTER_CS: u64 = 0x4c00;
pub(super) const HOST_CR0: u64 = 0x6c00;
pub(super) const HOST_CR3: u64 = 0x6c02;
pub(super) const HOST_CR4: u64 = 0x6c04;
pub(super) const HOST_FS_BASE: u64 = 0x6c06;
pub(super) const HOST_GS_BASE: u64 = 0x6c08;
pub(super) const HOST_TR_BASE: u64 = 0x6c0a;
pub(super) const HOST_GDTR_BASE: u64 = 0x6c0c;
pub(super) const HOST_IDTR_BASE: u64 = 0x6c0e;
pub(super) const HOST_SYSENTER_ESP: u64 = 0x6c10;
pub(super) const HOST_SYSENTER_EIP: u64 = 0x6c12;
pub(super) const HOST_RSP: u64 = 0x6c14;
pub(super) const HOST_RIP: u64 = 0x6c16;

pub(super) const MSR_BITMAP: u64 = 0x2004;
pub(super) const EXIT_STORE_LIST: u64 = 0x2006;
pub(super) const EXIT_LOAD_LIST: u64 = 0x2008;
pub(super) const ENTRY_LOAD_LIST: u64 = 0x200a;
pub(super) const COUNTER_OFFSET: u64 = 0x2010;
pub(super) const NESTED_POINTER: u64 = 0x201a;
pub(super) const PIN_CONTROLS: u64 = 0x4000;
pub(super) const PRIMARY_CONTROLS: u64 = 0x4002;
pub(super) const EXCEPTION_BITMAP: u64 = 0x4004;
pub(super) const PAGE_FAULT_MASK: u64 = 0x4006;
pub(super) const PAGE_FAULT_MATCH: u64 = 0x4008;
pub(super) const CR3_TARGETS: u64 = 0x400a;
pub(super) const EXIT_CONTROLS: u64 = 0x400c;
pub(super) const EXIT_STORE_COUNT: u64 = 0x400e;
pub(super) const EXIT_LOAD_COUNT: u64 = 0x4010;
pub(super) const ENTRY_CONTROLS: u64 = 0x4012;
pub(super) const ENTRY_LOAD_COUNT: u64 = 0x4014;
pub(super) const ENTRY_EVENT: u64 = 0x4016;
pub(super) const ENTRY_EVENT_CODE: u64 = 0x4018;
pub(super) const ENTRY_EVENT_LENGTH: u64 = 0x401a;
pub(super) const SECONDARY_CONTROLS: u64 = 0x401e;
pub(super) const TIMER: u64 = 0x482e;
pub(super) const CR0_MASK: u64 = 0x6000;
pub(super) const CR4_MASK: u64 = 0x6002;

pub(super) const FAULTING_PAGE: u64 = 0x2400;
pub(super) const INSTRUCTION_ERROR: u64 = 0x4400;
pub(super) const EXIT_REASON: u64 = 0x4402;
pub(super) const EXIT_EVENT: u64 = 0x4404;
pub(super) const EXIT_EVENT_CODE: u64 = 0x4406;
pub(super) const INTERRUPTED_EVENT: u64 = 0x4408;
pub(super) const INTERRUPTED_EVENT_CODE: u64 = 0x440a;
pub(super) const INSTRUCTION_LENGTH: u64 = 0x440c;
pub(super) const QUALIFICATION: u64 = 0x6400;

pub(super) const EFER: u64 = 0x2806;
pub(super) const BLOCKING: u64 = 0x4824;
pub(super) const CR0_SHADOW: u64 = 0x6004;
pub(super) const CR0: u64 = 0x6800;
pub(super) const RSP: u64 = 0x681c;
pub(super) const RIP: u64 = 0x681e;
pub(super) const RFLAGS: u64 = 0x6820;
pub(super) const PENDING_DEBUG: u64 = 0x6822;

const LINK: u64 = 0x2800;
const CR3: u64 = 0x6802;
const CR4: u64 = 0x6804;
const CR4_SHADOW: u64 = 0x6006;
const GDTR_LIMIT: u64 = 0x4810;
const GDTR_BASE: u64 = 0x6816;
const DR7: u64 = 0x681a;
const CS: u64 = 0x802;
pub(super) const CS_ACCESS: u64 = 0x4816;
const TR_LIMIT: u64 = 0x480e;
const LDTR_ACCESS: u64 = 0x4820;
const TR_ACCESS: u64 = 0x4822;

// Every field that holds what the guest's processor is, so writing them back resumes it.
pub(super) const GUEST: [u64; 54] = [
    0x800,
    CS,
    0x804,
    0x806,
    0x808,
    0x80a,
    0x80c,
    0x80e,
    LINK,
    0x2802,
    EFER,
    0x4800,
    0x4802,
    0x4804,
    0x4806,
    0x4808,
    0x480a,
    0x480c,
    TR_LIMIT,
    GDTR_LIMIT,
    0x4812,
    0x4814,
    CS_ACCESS,
    0x4818,
    0x481a,
    0x481c,
    0x481e,
    LDTR_ACCESS,
    TR_ACCESS,
    BLOCKING,
    0x4826,
    0x482a,
    CR0_SHADOW,
    CR4_SHADOW,
    CR0,
    CR3,
    CR4,
    0x6806,
    0x6808,
    0x680a,
    0x680c,
    0x680e,
    0x6810,
    0x6812,
    0x6814,
    GDTR_BASE,
    0x6818,
    DR7,
    RSP,
    RIP,
    RFLAGS,
    PENDING_DEBUG,
    0x6824,
    0x6826,
];

// A flat 64-bit processor with interrupts off, as an operating system's 64-bit entry expects it.
pub(super) const fn at_start(field: u64, start: Start) -> u64 {
    match field {
        0x800 | 0x804..=0x80a => START_DATA as u64,
        CS => START_CODE as u64,
        LINK => u64::MAX,
        EFER => control::START_EFER,
        0x4800..=0x480a => u32::MAX as u64,
        TR_LIMIT => 0x67,
        GDTR_LIMIT => START_TABLE_LIMIT as u64,
        CS_ACCESS => 0xa09b,
        0x4814..=0x481e => 0xc093,
        LDTR_ACCESS => 1 << 16,
        TR_ACCESS => 0x8b,
        CR0_SHADOW => control::START_CR0,
        CR4_SHADOW => control::START_CR4,
        CR0 => control::real_cr0(control::START_CR0),
        CR3 => start.cr3,
        CR4 => control::real_cr4(control::START_CR4),
        GDTR_BASE => start.gdt_base,
        DR7 => 1 << 10,
        RIP => start.rip,
        RFLAGS => 1 << 1,
        _ => 0,
    }
}
