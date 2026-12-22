#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

#[verus_verify]
pub const ORDER_BYTES: usize = 24;

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Verb {
    Start,
    // Starts a box that owns the spare device.
    Drive,
    // The box to copy, or none for the frozen image no order has touched.
    Clone { from: Option<u16> },
    Stop,
    Kill,
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Order {
    pub verb: Verb,
    // Never zero.
    pub subject: u16,
    pub group: u32,
    pub sequence: u64,
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Denial {
    // The order names a box of another trust group.
    Foreign,
    // The order names a box that must not run, or misses one that must.
    Unfit,
}

verus! {

pub open spec fn low(value: u16) -> u8 {
    value as u8
}

pub open spec fn high(value: u16) -> u8 {
    (value >> 8) as u8
}

pub open spec fn half(low: u8, high: u8) -> u16 {
    low as u16 | (high as u16) << 8
}

impl Verb {
    pub open spec fn code(self) -> u8 {
        match self {
            Verb::Start => 1,
            Verb::Clone { .. } => 2,
            Verb::Stop => 3,
            Verb::Kill => 4,
            Verb::Drive => 5,
        }
    }

    pub open spec fn source(self) -> u16 {
        match self {
            Verb::Clone { from: Some(from) } => from,
            _ => 0,
        }
    }
}

impl Order {
    // A box's name is never zero, so a zero in the wire form names no box.
    pub open spec fn formed(self) -> bool {
        self.subject != 0 && self.verb != (Verb::Clone { from: Some(0) })
    }

    pub open spec fn wire(self) -> Seq<u8> {
        let (group, sequence) = (self.group, self.sequence);
        seq![
            66u8, 79, 88, 49,
            self.verb.code(), 0,
            low(self.subject), high(self.subject),
            group as u8, (group >> 8) as u8, (group >> 16) as u8, (group >> 24) as u8,
            low(self.verb.source()), high(self.verb.source()),
            0, 0,
            sequence as u8, (sequence >> 8) as u8, (sequence >> 16) as u8, (sequence >> 24) as u8,
            (sequence >> 32) as u8, (sequence >> 40) as u8, (sequence >> 48) as u8,
            (sequence >> 56) as u8,
        ]
    }

    // Every box the order reaches is of the order's own trust group.
    pub open spec fn allowed(self, subject: Option<u32>, source: Option<u32>) -> bool {
        match self.verb {
            Verb::Start | Verb::Drive => subject is None,
            Verb::Clone { from: None } => subject is None,
            Verb::Clone { from: Some(_) } => subject is None && source == Some(self.group),
            Verb::Stop | Verb::Kill => subject == Some(self.group),
        }
    }
}

proof fn lemma_half(value: u16)
    ensures
        half(low(value), high(value)) == value,
{
    assert((value as u8) as u16 | ((value >> 8) as u8 as u16) << 8 == value) by (bit_vector);
}

proof fn lemma_half_bytes(first: u8, second: u8)
    ensures
        low(half(first, second)) == first,
        high(half(first, second)) == second,
{
    let value = first as u16 | (second as u16) << 8;
    assert(value as u8 == first && (value >> 8) as u8 == second) by (bit_vector)
        requires value == first as u16 | (second as u16) << 8;
}

proof fn lemma_half_zero()
    ensures
        low(0) == 0 && high(0) == 0,
{
    assert(0u16 as u8 == 0 && (0u16 >> 8) as u8 == 0) by (bit_vector);
}

} // verus!

#[verus_verify]
impl Order {
    #[verus_spec(r => ensures r@ == self.wire())]
    pub(crate) fn encode(self) -> [u8; ORDER_BYTES] {
        let (code, from) = match self.verb {
            Verb::Start => (1, 0),
            Verb::Clone { from: Some(from) } => (2, from),
            Verb::Clone { from: None } => (2, 0),
            Verb::Stop => (3, 0),
            Verb::Kill => (4, 0),
            Verb::Drive => (5, 0),
        };
        let (subject, group, sequence) = (self.subject, self.group, self.sequence);
        let bytes = [
            b'B',
            b'O',
            b'X',
            b'1',
            code,
            0,
            subject as u8,
            (subject >> 8) as u8,
            group as u8,
            (group >> 8) as u8,
            (group >> 16) as u8,
            (group >> 24) as u8,
            from as u8,
            (from >> 8) as u8,
            0,
            0,
            sequence as u8,
            (sequence >> 8) as u8,
            (sequence >> 16) as u8,
            (sequence >> 24) as u8,
            (sequence >> 32) as u8,
            (sequence >> 40) as u8,
            (sequence >> 48) as u8,
            (sequence >> 56) as u8,
        ];
        proof! { assert(bytes@ =~= self.wire()); }
        bytes
    }

    #[verus_spec(r =>
        ensures
            r matches Some(order) ==> order.formed() && order.wire() == bytes@,
            r is None ==> forall|order: Order| order.formed() ==> order.wire() != bytes@,
    )]
    pub(crate) fn decode(bytes: &[u8; ORDER_BYTES]) -> Option<Self> {
        let subject = u16::from(bytes[6]) | u16::from(bytes[7]) << 8;
        let from = u16::from(bytes[12]) | u16::from(bytes[13]) << 8;
        let group = u32::from(bytes[8])
            | u32::from(bytes[9]) << 8
            | u32::from(bytes[10]) << 16
            | u32::from(bytes[11]) << 24;
        let sequence = u64::from(bytes[16])
            | u64::from(bytes[17]) << 8
            | u64::from(bytes[18]) << 16
            | u64::from(bytes[19]) << 24
            | u64::from(bytes[20]) << 32
            | u64::from(bytes[21]) << 40
            | u64::from(bytes[22]) << 48
            | u64::from(bytes[23]) << 56;
        proof! {
            lemma_half_zero();
            lemma_half_bytes(bytes[6], bytes[7]);
            lemma_half_bytes(bytes[12], bytes[13]);
            let (a, b, c, d) = (bytes[8], bytes[9], bytes[10], bytes[11]);
            assert(group as u8 == a && (group >> 8) as u8 == b && (group >> 16) as u8 == c
                && (group >> 24) as u8 == d) by (bit_vector)
                requires group == a as u32 | (b as u32) << 8 | (c as u32) << 16 | (d as u32) << 24;
            let (a, b, c, d) = (bytes[16], bytes[17], bytes[18], bytes[19]);
            let (e, f, g, h) = (bytes[20], bytes[21], bytes[22], bytes[23]);
            assert(sequence as u8 == a && (sequence >> 8) as u8 == b && (sequence >> 16) as u8 == c
                && (sequence >> 24) as u8 == d && (sequence >> 32) as u8 == e
                && (sequence >> 40) as u8 == f && (sequence >> 48) as u8 == g
                && (sequence >> 56) as u8 == h) by (bit_vector)
                requires sequence == a as u64 | (b as u64) << 8 | (c as u64) << 16
                    | (d as u64) << 24 | (e as u64) << 32 | (f as u64) << 40 | (g as u64) << 48
                    | (h as u64) << 56;
            assert forall|order: Order| order.formed() && #[trigger] order.wire() == bytes@
                implies bytes[0] == 66 && bytes[1] == 79 && bytes[2] == 88 && bytes[3] == 49
                    && bytes[5] == 0 && bytes[14] == 0 && bytes[15] == 0 && subject != 0
                    && bytes[4] == order.verb.code() && from == order.verb.source() by {
                let wire = order.wire();
                assert(bytes[0] == wire[0] && bytes[1] == wire[1] && bytes[2] == wire[2]
                    && bytes[3] == wire[3] && bytes[4] == wire[4] && bytes[5] == wire[5]
                    && bytes[6] == wire[6] && bytes[7] == wire[7] && bytes[12] == wire[12]
                    && bytes[13] == wire[13] && bytes[14] == wire[14] && bytes[15] == wire[15]);
                lemma_half(order.subject);
                lemma_half(order.verb.source());
            }
        }
        if bytes[0] != b'B'
            || bytes[1] != b'O'
            || bytes[2] != b'X'
            || bytes[3] != b'1'
            || bytes[5] != 0
            || bytes[14] != 0
            || bytes[15] != 0
            || subject == 0
        {
            return None;
        }
        let verb = match (bytes[4], from) {
            (1, 0) => Verb::Start,
            (2, 0) => Verb::Clone { from: None },
            (2, from) => Verb::Clone { from: Some(from) },
            (3, 0) => Verb::Stop,
            (4, 0) => Verb::Kill,
            (5, 0) => Verb::Drive,
            _ => return None,
        };
        let order = Self {
            verb,
            subject,
            group,
            sequence,
        };
        proof! { assert(order.wire() =~= bytes@); }
        Some(order)
    }

    // `subject` and `source` are the trust groups of the boxes the order names, where they run.
    #[verus_spec(r => ensures r is Ok <==> self.allowed(subject, source))]
    pub fn check(&self, subject: Option<u32>, source: Option<u32>) -> Result<(), Denial> {
        let named = match self.verb {
            Verb::Start | Verb::Drive | Verb::Clone { from: None } => {
                return match subject {
                    None => Ok(()),
                    Some(_) => Err(Denial::Unfit),
                };
            }
            Verb::Clone { from: Some(_) } => {
                if subject.is_some() {
                    return Err(Denial::Unfit);
                }
                source
            }
            Verb::Stop | Verb::Kill => subject,
        };
        match named {
            None => Err(Denial::Unfit),
            Some(group) if group == self.group => Ok(()),
            Some(_) => Err(Denial::Foreign),
        }
    }
}

#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Refusal {
    Unproven,
    Malformed,
    Replayed,
}

// The sequence of the last order admitted.
#[verus_verify]
#[derive(Debug)]
pub(crate) struct Sequence(pub(crate) u64);

#[verus_verify]
impl Sequence {
    #[verus_spec(r => ensures r.0 == 0)]
    pub(crate) const fn new() -> Self {
        Self(0)
    }

    // `proven` says that the order's tag is the one the key gives these bytes.
    #[verus_spec(r =>
        ensures
            r is Err ==> *final(self) == *old(self),
            r matches Ok(order) ==> {
                &&& proven
                &&& order.formed()
                &&& order.wire() == bytes@
                &&& order.sequence > old(self).0
                &&& final(self).0 == order.sequence
            },
    )]
    pub(crate) fn admit(
        &mut self,
        bytes: &[u8; ORDER_BYTES],
        proven: bool,
    ) -> Result<Order, Refusal> {
        if !proven {
            return Err(Refusal::Unproven);
        }
        let Some(order) = Order::decode(bytes) else {
            return Err(Refusal::Malformed);
        };
        if order.sequence <= self.0 {
            return Err(Refusal::Replayed);
        }
        self.0 = order.sequence;
        Ok(order)
    }
}
