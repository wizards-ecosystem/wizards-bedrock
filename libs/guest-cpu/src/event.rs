use native_abi::guest::Width;

const VALID: u32 = 1 << 31;
const DELIVERS_CODE: u32 = 1 << 11;
const KIND_SHIFT: u32 = 8;
const KIND_MASK: u32 = 7;
const EXTERNAL: u32 = 0;
const EXCEPTION: u32 = 3;
// Software interrupts and exceptions resume after their instruction, so they carry its length.
const SOFTWARE: core::ops::RangeInclusive<u32> = 4..=6;

pub const DEBUG: u8 = 1;
pub const NON_MASKABLE: u8 = 2;
pub const INVALID_OPCODE: u8 = 6;
pub const PROTECTION: u8 = 13;
pub const ALIGNMENT: u8 = 17;
pub const MACHINE_CHECK: u8 = 18;

// An event for the next guest entry to deliver.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Injection {
    pub information: u32,
    pub code: u32,
    pub length: u32,
}

impl Injection {
    pub const fn interrupt(vector: u8) -> Self {
        Self {
            information: VALID | EXTERNAL << KIND_SHIFT | vector as u32,
            code: 0,
            length: 0,
        }
    }

    pub const fn exception(vector: u8) -> Self {
        let code = if vector == PROTECTION {
            DELIVERS_CODE
        } else {
            0
        };
        Self {
            information: VALID | EXCEPTION << KIND_SHIFT | code | vector as u32,
            code: 0,
            length: 0,
        }
    }

    // What an exit cut short, or an exception it reports, in the form the next entry takes.
    pub fn again(information: u32, code: u32, length: u32) -> Option<Self> {
        if information & VALID == 0 {
            return None;
        }
        Some(Self {
            information: information & (VALID | DELIVERS_CODE | KIND_MASK << KIND_SHIFT | 0xff),
            code: if information & DELIVERS_CODE != 0 {
                code
            } else {
                0
            },
            length: if SOFTWARE.contains(&(information >> KIND_SHIFT & KIND_MASK)) {
                length
            } else {
                0
            },
        })
    }

    pub const fn vector(self) -> u8 {
        self.information as u8
    }

    pub const fn external(self) -> Option<u8> {
        if self.information >> KIND_SHIFT & KIND_MASK == EXTERNAL {
            Some(self.vector())
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct PortAccess {
    pub port: u16,
    pub width: Width,
    pub reads: bool,
}

impl PortAccess {
    // `None` is a string or malformed access.
    pub const fn from_qualification(qualification: u64) -> Option<Self> {
        const READS: u64 = 1 << 3;
        const STRING: u64 = 1 << 4;
        if qualification & STRING != 0 {
            return None;
        }
        let Some(width) = Width::from_bytes((qualification & 7) as u8 + 1) else {
            return None;
        };
        Some(Self {
            port: (qualification >> 16) as u16,
            width,
            reads: qualification & READS != 0,
        })
    }
}

pub const fn port_value(register: u64, width: Width) -> u32 {
    match width {
        Width::Byte => register as u8 as u32,
        Width::Word => register as u16 as u32,
        Width::Long => register as u32,
    }
}

// A long read clears the upper half of the register, a narrower one keeps the rest.
pub const fn merge_port_value(register: u64, width: Width, value: u32) -> u64 {
    match width {
        Width::Byte => register & !0xff | value as u8 as u64,
        Width::Word => register & !0xffff | value as u16 as u64,
        Width::Long => value as u64,
    }
}

// Breakpoint registers that hold what the guest wrote and never arm the processor's own.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DebugRegisters {
    addresses: [u64; 4],
    status: u64,
    control: u64,
}

const STATUS_FIXED: u64 = 0xffff_0ff0;
const STATUS_WRITABLE: u64 = 0xe00f;
const CONTROL_FIXED: u64 = 1 << 10;
const CONTROL_WRITABLE: u64 = 0xffff_23ff;

impl DebugRegisters {
    pub const START: Self = Self {
        addresses: [0; 4],
        status: STATUS_FIXED,
        control: CONTROL_FIXED,
    };

    pub const fn read(&self, register: u8) -> u64 {
        match register & 7 {
            at @ 0..=3 => self.addresses[at as usize],
            4 | 6 => self.status,
            _ => self.control,
        }
    }

    #[must_use = "a refused write is a general protection fault"]
    pub const fn write(&mut self, register: u8, value: u64) -> bool {
        match register & 7 {
            at @ 0..=3 => self.addresses[at as usize] = value,
            _ if value >> 32 != 0 => return false,
            4 | 6 => self.status = value & STATUS_WRITABLE | STATUS_FIXED,
            _ => self.control = value & CONTROL_WRITABLE | CONTROL_FIXED,
        }
        true
    }

    pub const fn report(&mut self, qualification: u64) {
        self.status = self.status & !0xf | qualification & STATUS_WRITABLE | STATUS_FIXED;
    }
}
