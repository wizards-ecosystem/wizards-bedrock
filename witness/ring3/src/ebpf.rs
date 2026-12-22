pub(super) type Slot = [u8; 8];

mod opcode {
    pub(super) const EXIT: u8 = 0x95;
    pub(super) const JUMP_IF_EQUAL: u8 = 0x15;
    pub(super) const MOVE: u8 = 0xb7;
}

pub(super) const EXIT: Slot = slot(opcode::EXIT, 0, 0, 0, 0);

pub(super) const fn slot(code: u8, to: u8, from: u8, offset: i16, immediate: i32) -> Slot {
    let [o0, o1] = offset.to_le_bytes();
    let [i0, i1, i2, i3] = immediate.to_le_bytes();
    [code, from << 4 | to, o0, o1, i0, i1, i2, i3]
}

pub(super) const fn set(to: u8, value: u32) -> Slot {
    slot(opcode::MOVE, to, 0, 0, value as i32)
}

pub(super) const fn jump_if_equal(register: u8, value: u32, distance: i16) -> Slot {
    slot(opcode::JUMP_IF_EQUAL, register, 0, distance, value as i32)
}
