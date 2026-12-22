pub mod rights {
    pub const SITE: u32 = 0;
    pub const OBJECT_TYPE: u32 = 1;
    pub const HELD: u32 = 2;
    pub const ASKED: u32 = 3;
    pub const FOREIGN: u32 = 4;

    pub const REFUSE: u32 = 0;
    pub const ALLOW: u32 = 1;
}

pub mod ingress {
    pub const FRAME_LENGTH: u32 = 0;

    pub const DROP: u32 = 0;
    pub const PASS: u32 = 1;
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Effects(u8);

impl Effects {
    pub(crate) const NONE: Self = Self(0);
    pub(crate) const CONTEXT: Self = Self(1);
    pub(crate) const FRAME: Self = Self(1 << 1);
    const ALL: Self = Self::CONTEXT.with(Self::FRAME);

    pub(crate) const fn decode(bits: u8) -> Option<Self> {
        if bits & !Self::ALL.0 == 0 {
            Some(Self(bits))
        } else {
            None
        }
    }

    pub(crate) const fn encode(self) -> u8 {
        self.0
    }

    pub(crate) const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    pub(crate) const fn admits(self, used: Self) -> bool {
        used.0 & !self.0 == 0
    }
}

// The verdicts are the values below `verdicts`; any other value counts as `closed`.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Descriptor {
    pub context_words: usize,
    pub closed: u32,
    pub verdicts: u32,
    pub(crate) effects: Effects,
    pub(crate) cost_limit: u32,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Hook {
    Rights = 1,
    Ingress = 2,
}

impl Hook {
    pub const fn descriptor(self) -> Descriptor {
        match self {
            Self::Rights => Descriptor {
                context_words: rights::FOREIGN as usize + 1,
                closed: rights::REFUSE,
                verdicts: rights::ALLOW + 1,
                effects: Effects::CONTEXT,
                cost_limit: 256,
            },
            Self::Ingress => Descriptor {
                context_words: ingress::FRAME_LENGTH as usize + 1,
                closed: ingress::DROP,
                verdicts: ingress::PASS + 1,
                effects: Effects::CONTEXT.with(Effects::FRAME),
                cost_limit: 4096,
            },
        }
    }

    pub(crate) const fn decode(code: u8) -> Option<Self> {
        match code {
            1 => Some(Self::Rights),
            2 => Some(Self::Ingress),
            _ => None,
        }
    }
}
