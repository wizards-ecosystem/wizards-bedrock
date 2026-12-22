use crate::header::{HEADER_BYTES, Header};
use crate::hook::Hook;
use crate::instruction::{INSTRUCTION_BYTES, Instruction, Register, RegisterType, Registers};
use crate::{ENTRY_COST, EXIT_COST, FormError, MAX_INSTRUCTIONS, MAX_NESTING};

#[derive(Clone, Copy, Debug)]
pub struct Checked<'a> {
    code: &'a [[u8; INSTRUCTION_BYTES]],
    hook: Hook,
    registers: Registers,
}

impl Checked<'_> {
    pub const fn hook(&self) -> Hook {
        self.hook
    }

    pub const fn register_type(&self, register: Register) -> Option<RegisterType> {
        if self.registers.words & register.bit() != 0 {
            Some(RegisterType::Word)
        } else if self.registers.flags & register.bit() != 0 {
            Some(RegisterType::Flag)
        } else {
            None
        }
    }

    pub const fn instruction_count(&self) -> usize {
        self.code.len()
    }

    pub const fn instruction(&self, index: usize) -> Option<Instruction> {
        if index < self.code.len() {
            Instruction::decode(self.code[index])
        } else {
            None
        }
    }
}

pub const fn check(program: &[u8], hook: Hook) -> Result<Checked<'_>, FormError> {
    let Some((header, code)) = program.split_first_chunk::<HEADER_BYTES>() else {
        return Err(FormError::Length);
    };
    let header = match Header::decode(header) {
        Ok(header) => header,
        Err(error) => return Err(error),
    };
    if header.hook as u8 != hook as u8 {
        return Err(FormError::WrongHook);
    }
    let cost = match infer_cost(header, code) {
        Ok(cost) => cost,
        Err(error) => return Err(error),
    };
    if cost > header.cost || header.cost > hook.descriptor().cost_limit {
        return Err(FormError::Cost);
    }
    Ok(Checked {
        code: code.as_chunks().0,
        hook,
        registers: header.registers,
    })
}

#[derive(Clone, Copy, Debug)]
struct Flow {
    written: u8,
    cost: u32,
    decided: bool,
}

impl Flow {
    const fn enter(written: u8) -> Self {
        Self {
            written,
            cost: 0,
            decided: false,
        }
    }

    const fn then(self, cost: u32) -> Result<Self, FormError> {
        match self.cost.checked_add(cost) {
            Some(cost) => Ok(Self { cost, ..self }),
            None => Err(FormError::Cost),
        }
    }

    const fn join(self, other: Self) -> Self {
        let written = match (self.decided, other.decided) {
            (true, _) => other.written,
            (false, true) => self.written,
            (false, false) => self.written & other.written,
        };
        Self {
            written,
            cost: if self.cost > other.cost {
                self.cost
            } else {
                other.cost
            },
            decided: self.decided && other.decided,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Block {
    Then { outer: Flow },
    Else { outer: Flow, then: Flow },
    Repeat { outer: Flow, count: u32 },
}

// Reads everything in the header but its declared cost.
pub(crate) const fn infer_cost(header: Header, code: &[u8]) -> Result<u32, FormError> {
    let hook = header.hook.descriptor();
    if !hook.effects.admits(header.effects) {
        return Err(FormError::Effect);
    }
    let (code, rest) = code.as_chunks::<INSTRUCTION_BYTES>();
    if !rest.is_empty() || code.len() > MAX_INSTRUCTIONS {
        return Err(FormError::Length);
    }

    let mut blocks = [Block::Then {
        outer: Flow::enter(0),
    }; MAX_NESTING];
    let mut depth = 0;
    let mut flow = Flow::enter(0);
    let mut index = 0;
    while index < code.len() {
        let Some(instruction) = Instruction::decode(code[index]) else {
            return Err(FormError::Instruction);
        };
        index += 1;

        if flow.decided
            && !matches!(
                instruction,
                Instruction::Else | Instruction::EndIf | Instruction::EndRepeat
            )
        {
            return Err(FormError::AfterVerdict);
        }
        if !header.effects.admits(instruction.effect()) {
            return Err(FormError::Effect);
        }
        let access = instruction.access(header.registers);
        if !header.registers.contains(access.reads) || !header.registers.contains(access.writes) {
            return Err(FormError::WrongType);
        }
        if access.reads.all() & !flow.written != 0 {
            return Err(FormError::Unwritten);
        }
        flow.written |= access.writes.all();
        flow = match flow.then(instruction.cost()) {
            Ok(flow) => flow,
            Err(error) => return Err(error),
        };

        match instruction {
            Instruction::Input { word, .. } => {
                if word as usize >= hook.context_words {
                    return Err(FormError::ContextWord);
                }
            }
            Instruction::If { .. } | Instruction::Repeat { .. } => {
                if depth >= MAX_NESTING {
                    return Err(FormError::TooDeep);
                }
                blocks[depth] = match instruction {
                    Instruction::Repeat { count } => Block::Repeat { outer: flow, count },
                    _ => Block::Then { outer: flow },
                };
                depth += 1;
                flow = Flow::enter(flow.written);
            }
            Instruction::Else | Instruction::EndIf | Instruction::EndRepeat => {
                if depth == 0 {
                    return Err(FormError::Unbalanced);
                }
                let top = depth - 1;
                match (instruction, blocks[top]) {
                    (Instruction::Else, Block::Then { outer }) => {
                        blocks[top] = Block::Else { outer, then: flow };
                        flow = Flow::enter(outer.written);
                    }
                    (Instruction::EndIf, Block::Then { outer }) => {
                        flow = match close(outer, flow.join(Flow::enter(outer.written)), 1) {
                            Ok(flow) => flow,
                            Err(error) => return Err(error),
                        };
                        depth = top;
                    }
                    (Instruction::EndIf, Block::Else { outer, then }) => {
                        flow = match close(outer, then.join(flow), 1) {
                            Ok(flow) => flow,
                            Err(error) => return Err(error),
                        };
                        depth = top;
                    }
                    (Instruction::EndRepeat, Block::Repeat { outer, count }) => {
                        if flow.decided {
                            return Err(FormError::VerdictInRepeat);
                        }
                        flow = match close(outer, flow, count) {
                            Ok(flow) => flow,
                            Err(error) => return Err(error),
                        };
                        depth = top;
                    }
                    _ => return Err(FormError::Unbalanced),
                }
            }
            Instruction::Decide { .. } | Instruction::DecideConstant { .. } => flow.decided = true,
            Instruction::Constant { .. }
            | Instruction::ConstantHigh { .. }
            | Instruction::Move { .. }
            | Instruction::Binary { .. }
            | Instruction::Load { .. } => {}
        }
    }
    if depth != 0 {
        return Err(FormError::Unbalanced);
    }
    if !flow.decided {
        return Err(FormError::NoVerdict);
    }
    match flow.then(ENTRY_COST + EXIT_COST) {
        Ok(flow) => Ok(flow.cost),
        Err(error) => Err(error),
    }
}

const fn close(outer: Flow, inner: Flow, count: u32) -> Result<Flow, FormError> {
    let Some(cost) = inner.cost.checked_mul(count) else {
        return Err(FormError::Cost);
    };
    Flow {
        cost: outer.cost,
        ..inner
    }
    .then(cost)
}
