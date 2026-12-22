use native_abi::guest::Width;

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
