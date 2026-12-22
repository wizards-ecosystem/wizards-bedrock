use extension_form::{Hook, MAX_NESTING};

use crate::instruction::{Instruction, decode, following, is_second_half};
use crate::{EbpfError, MAX_SLOTS, Reason, SLOT_BYTES};

const NO_INSTRUCTION: u8 = u8::MAX;

// The blocks each instruction and what follows it need when a branch puts its shallower side inside
// one. Every jump goes forward, so one pass from the end finds them.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Nesting([u8; MAX_SLOTS]);

impl Nesting {
    // Requires at most `MAX_SLOTS` slots.
    pub(crate) const fn measure(slots: &[[u8; SLOT_BYTES]], hook: Hook) -> Result<Self, EbpfError> {
        let mut nesting = Self([NO_INSTRUCTION; MAX_SLOTS]);
        let mut slot = slots.len();
        while slot > 0 {
            slot -= 1;
            if slot > 0 && is_second_half(slots, slot) && following(slots, slot - 1) == slot + 1 {
                continue;
            }
            nesting.0[slot] = match nesting.need(slots, slot, hook) {
                Ok(blocks) => blocks,
                Err(reason) => return Err(EbpfError::Refused { slot, reason }),
            };
        }
        Ok(nesting)
    }

    pub(crate) const fn at(&self, slot: usize) -> Option<u8> {
        if slot < MAX_SLOTS && self.0[slot] != NO_INSTRUCTION {
            Some(self.0[slot])
        } else {
            None
        }
    }

    const fn need(
        &self,
        slots: &[[u8; SLOT_BYTES]],
        slot: usize,
        hook: Hook,
    ) -> Result<u8, Reason> {
        let Some(instruction) = decode(slots, slot, hook) else {
            return Err(Reason::Instruction);
        };
        let next = self.at(following(slots, slot));
        let blocks = match instruction {
            Instruction::Exit => Some(0),
            Instruction::Jump { target } => self.at_target(target),
            Instruction::Branch { target, .. } => match (self.at_target(target), next) {
                (Some(taken), Some(next)) if taken == next => Some(next + 1),
                (Some(taken), Some(next)) => Some(if taken > next { taken } else { next }),
                _ => None,
            },
            _ => next,
        };
        match blocks {
            Some(blocks) if blocks as usize > MAX_NESTING => Err(Reason::TooDeep),
            Some(blocks) => Ok(blocks),
            None => Err(Reason::Target),
        }
    }

    const fn at_target(&self, target: Option<usize>) -> Option<u8> {
        match target {
            Some(target) => self.at(target),
            None => None,
        }
    }
}
