use extension_form::{REGISTERS, Register};

// The stack pointer is left out, so no instruction that takes a register can move it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub(crate) enum MachineRegister {
    Rax = 0,
    Rcx = 1,
    Rdx = 2,
    Rsi = 6,
    Rdi = 7,
    R8 = 8,
    R9 = 9,
    R10 = 10,
    R11 = 11,
    R12 = 12,
    R13 = 13,
    R14 = 14,
    R15 = 15,
}

pub(crate) const CONTEXT: MachineRegister = MachineRegister::Rdi;
pub(crate) const FRAME: MachineRegister = MachineRegister::Rsi;
pub(crate) const FRAME_LENGTH: MachineRegister = MachineRegister::Rdx;
pub(crate) const VALUE: MachineRegister = MachineRegister::Rax;
pub(crate) const MASK: MachineRegister = MachineRegister::Rcx;

pub(crate) const SAVED: [MachineRegister; 4] = [
    MachineRegister::R12,
    MachineRegister::R13,
    MachineRegister::R14,
    MachineRegister::R15,
];

const HOMES: [MachineRegister; REGISTERS] = [
    MachineRegister::R8,
    MachineRegister::R9,
    MachineRegister::R10,
    MachineRegister::R11,
    MachineRegister::R12,
    MachineRegister::R13,
    MachineRegister::R14,
    MachineRegister::R15,
];

pub(crate) const fn home(register: Register) -> MachineRegister {
    HOMES[register.index()]
}

impl MachineRegister {
    pub(crate) const fn low(self) -> u8 {
        self as u8 & 7
    }

    pub(crate) const fn high(self) -> u8 {
        self as u8 >> 3
    }
}
