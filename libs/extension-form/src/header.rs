use crate::hook::{Effects, Hook};
use crate::instruction::Registers;
use crate::{FormError, REGISTERS};

const MAGIC: [u8; 4] = *b"WZXF";
const VERSION: u8 = 1;

const UNUSED: u8 = 0;
const WORD: u8 = 1;
const FLAG: u8 = 2;

pub(crate) const HEADER_BYTES: usize = 12 + REGISTERS;

#[derive(Clone, Copy, Debug)]
pub(crate) struct Header {
    pub(crate) hook: Hook,
    pub(crate) effects: Effects,
    pub(crate) registers: Registers,
    pub(crate) cost: u32,
}

impl Header {
    pub(crate) const fn decode(bytes: &[u8; HEADER_BYTES]) -> Result<Self, FormError> {
        let [
            m0,
            m1,
            m2,
            m3,
            version,
            hook,
            effects,
            count,
            c0,
            c1,
            c2,
            c3,
            types @ ..,
        ] = *bytes;
        if u32::from_le_bytes([m0, m1, m2, m3]) != u32::from_le_bytes(MAGIC) || version != VERSION {
            return Err(FormError::Header);
        }
        let Some(hook) = Hook::decode(hook) else {
            return Err(FormError::Header);
        };
        let Some(effects) = Effects::decode(effects) else {
            return Err(FormError::Header);
        };
        let count = count as usize;
        if count > REGISTERS {
            return Err(FormError::Header);
        }
        let mut registers = Registers::NONE;
        let mut index = 0;
        while index < REGISTERS {
            match (index < count, types[index]) {
                (true, WORD) => registers.words |= 1 << index,
                (true, FLAG) => registers.flags |= 1 << index,
                (false, UNUSED) => {}
                _ => return Err(FormError::Header),
            }
            index += 1;
        }
        Ok(Self {
            hook,
            effects,
            registers,
            cost: u32::from_le_bytes([c0, c1, c2, c3]),
        })
    }

    pub(crate) const fn encode(self) -> [u8; HEADER_BYTES] {
        let mut types = [UNUSED; REGISTERS];
        let mut index = 0;
        while index < REGISTERS {
            let bit = 1 << index;
            if self.registers.words & bit != 0 {
                types[index] = WORD;
            } else if self.registers.flags & bit != 0 {
                types[index] = FLAG;
            }
            index += 1;
        }
        let [m0, m1, m2, m3] = MAGIC;
        let [c0, c1, c2, c3] = self.cost.to_le_bytes();
        let [t0, t1, t2, t3, t4, t5, t6, t7] = types;
        let count = self.registers.all().count_ones() as u8;
        let (hook, effects) = (self.hook as u8, self.effects.encode());
        [
            m0, m1, m2, m3, VERSION, hook, effects, count, c0, c1, c2, c3, t0, t1, t2, t3, t4, t5,
            t6, t7,
        ]
    }
}
