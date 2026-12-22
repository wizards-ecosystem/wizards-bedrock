#[cfg(verus_only)]
use vstd::prelude::*;
use vstd::prelude::{proof, verus, verus_spec, verus_verify};

#[verus_verify]
const VALID: u32 = 1 << 31;
#[verus_verify]
const DELIVERS_CODE: u32 = 1 << 11;
#[verus_verify]
const KIND: u32 = 7 << 8;
#[verus_verify]
const EXTERNAL: u32 = 0;
#[verus_verify]
const NON_MASKABLE_KIND: u32 = 2 << 8;
#[verus_verify]
const EXCEPTION: u32 = 3 << 8;
// Software interrupts and exceptions resume after their instruction, so they carry its length.
#[verus_verify]
const SOFTWARE_INTERRUPT: u32 = 4 << 8;
#[verus_verify]
const PRIVILEGED_EXCEPTION: u32 = 5 << 8;
#[verus_verify]
const SOFTWARE_EXCEPTION: u32 = 6 << 8;
#[verus_verify]
const LONGEST_INSTRUCTION: u32 = 15;

#[verus_verify]
pub const DEBUG: u8 = 1;
#[verus_verify]
pub const NON_MASKABLE: u8 = 2;
#[verus_verify]
pub const ALIGNMENT: u8 = 17;
#[verus_verify]
pub const MACHINE_CHECK: u8 = 18;

#[verus_verify]
const INVALID_OPCODE: u32 = 6;
#[verus_verify]
const PROTECTION: u32 = 13;

// An event for the next guest entry to deliver, in the one form the processor accepts.
#[verus_verify]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Injection {
    information: u32,
    code: u32,
    length: u32,
}

verus! {

// The exceptions that push an error code in protected mode.
pub open spec fn pushes_code(vector: u32) -> bool {
    vector == 8 || 10 <= vector <= 14 || vector == 17
}

// What the processor checks of an event before it enters a guest that runs in protected mode.
pub open spec fn enterable(information: u32, code: u32, length: u32) -> bool {
    let vector = information & 0xff;
    let kind = information & 0x700;
    &&& information & 0x7fff_f000 == 0
    &&& information & 0x8000_0000 != 0
    &&& kind != 0x100 && kind != 0x700
    &&& kind == 0x200 ==> vector == 2
    &&& kind == 0x300 ==> vector <= 31
    &&& (information & 0x800 != 0) == (kind == 0x300 && pushes_code(vector))
    &&& code <= 0xffff
    &&& information & 0x800 == 0 ==> code == 0
    &&& if kind == 0x400 || kind == 0x500 || kind == 0x600 {
        1 <= length <= 15
    } else {
        length == 0
    }
}

proof fn lemma_masks()
    ensures
        VALID == 0x8000_0000,
        DELIVERS_CODE == 0x800,
        KIND == 0x700,
        NON_MASKABLE_KIND == 0x200,
        EXCEPTION == 0x300,
        SOFTWARE_INTERRUPT == 0x400,
        PRIVILEGED_EXCEPTION == 0x500,
        SOFTWARE_EXCEPTION == 0x600,
{
    assert(1u32 << 31 == 0x8000_0000 && 1u32 << 11 == 0x800 && 7u32 << 8 == 0x700
        && 2u32 << 8 == 0x200 && 3u32 << 8 == 0x300 && 4u32 << 8 == 0x400 && 5u32 << 8 == 0x500
        && 6u32 << 8 == 0x600) by (bit_vector);
}

proof fn lemma_built(kind: u32, code: bool, vector: u32)
    requires
        vector <= 0xff,
        kind == 0 || kind == 0x300,
    ensures
        ({
            let information = 0x8000_0000 | kind | (if code { 0x800u32 } else { 0 }) | vector;
            &&& information & 0x7fff_f000 == 0
            &&& information & 0x8000_0000 != 0
            &&& information & 0x700 == kind
            &&& information & 0xff == vector
            &&& (information & 0x800 != 0) == code
        }),
{
    let flag = if code { 0x800u32 } else { 0 };
    assert((vector <= 0xff && (kind == 0 || kind == 0x300) && (flag == 0 || flag == 0x800)) ==> {
        let information = 0x8000_0000u32 | kind | flag | vector;
        &&& information & 0x7fff_f000 == 0
        &&& information & 0x8000_0000 != 0
        &&& information & 0x700 == kind
        &&& information & 0xff == vector
        &&& information & 0x800 == flag
    }) by (bit_vector);
}

proof fn lemma_kept(reported: u32)
    ensures
        ({
            let kept = reported & (0x8000_0000u32 | 0x800 | 0x700 | 0xff);
            &&& kept & 0x7fff_f000 == 0
            &&& kept & 0x8000_0000 == reported & 0x8000_0000
            &&& kept & 0x800 == reported & 0x800
            &&& kept & 0x700 == reported & 0x700
            &&& kept & 0xff == reported & 0xff
        }),
{
    assert({
        let kept = reported & (0x8000_0000u32 | 0x800 | 0x700 | 0xff);
        &&& kept & 0x7fff_f000 == 0
        &&& kept & 0x8000_0000 == reported & 0x8000_0000
        &&& kept & 0x800 == reported & 0x800
        &&& kept & 0x700 == reported & 0x700
        &&& kept & 0xff == reported & 0xff
    }) by (bit_vector);
}

impl Injection {
    pub closed spec fn is_enterable(self) -> bool {
        enterable(self.information, self.code, self.length)
    }

    pub closed spec fn spec_information(self) -> u32 {
        self.information
    }
}

}

#[verus_spec(r => ensures r == pushes_code(vector))]
const fn has_code(vector: u32) -> bool {
    matches!(vector, 8 | 10..=14 | 17)
}

#[verus_verify]
impl Injection {
    #[verus_spec(r => ensures
        r.is_enterable(),
        r.spec_information() & 0x700 == 0,
        r.spec_information() & 0xff == vector,
    )]
    pub const fn interrupt(vector: u8) -> Self {
        proof! {
            lemma_masks();
            lemma_built(0, false, vector as u32);
            assert(0x8000_0000u32 | 0 | 0 | (vector as u32) == 0x8000_0000u32 | 0 | (vector as u32))
                by (bit_vector);
        }
        Self {
            information: VALID | EXTERNAL | vector as u32,
            code: 0,
            length: 0,
        }
    }

    #[verus_spec(r => ensures
        r.is_enterable(),
        r.spec_information() & 0x700 == 0x300,
        r.spec_information() & 0xff == 6,
    )]
    pub const fn invalid_opcode() -> Self {
        proof! {
            lemma_masks();
            lemma_built(0x300, false, 6);
            assert(0x8000_0000u32 | 0x300 | 0 | 6 == 0x8000_0000u32 | 0x300 | 6) by (bit_vector);
        }
        Self {
            information: VALID | EXCEPTION | INVALID_OPCODE,
            code: 0,
            length: 0,
        }
    }

    #[verus_spec(r => ensures
        r.is_enterable(),
        r.spec_information() & 0x700 == 0x300,
        r.spec_information() & 0xff == 13,
    )]
    pub const fn protection() -> Self {
        proof! {
            lemma_masks();
            lemma_built(0x300, true, 13);
        }
        Self {
            information: VALID | EXCEPTION | DELIVERS_CODE | PROTECTION,
            code: 0,
            length: 0,
        }
    }

    // What an exit cut short, or an exception it reports, in the form the next entry takes. `None`
    // is no event, or one that the entry would refuse.
    #[verus_spec(r => ensures
        r matches Some(event) ==> event.is_enterable()
            && event.spec_information() & 0x7ff == information & 0x7ff,
        enterable(information, code, length) ==> r is Some,
    )]
    pub const fn again(information: u32, code: u32, length: u32) -> Option<Self> {
        proof! {
            lemma_masks();
            lemma_kept(information);
            assert((information & (0x8000_0000u32 | 0x800 | 0x700 | 0xff)) & 0x7ff
                == information & 0x7ff) by (bit_vector);
            assert({
                let kind = information & 0x700;
                kind == 0 || kind == 0x100 || kind == 0x200 || kind == 0x300 || kind == 0x400
                    || kind == 0x500 || kind == 0x600 || kind == 0x700
            }) by (bit_vector);
        }
        let vector = information & 0xff;
        let kind = information & KIND;
        let coded = information & DELIVERS_CODE != 0;
        let fits = match kind {
            EXTERNAL => true,
            NON_MASKABLE_KIND => vector == NON_MASKABLE as u32,
            EXCEPTION => vector <= 31,
            SOFTWARE_INTERRUPT | PRIVILEGED_EXCEPTION | SOFTWARE_EXCEPTION => {
                length != 0 && length <= LONGEST_INSTRUCTION
            }
            _ => false,
        };
        if information & VALID == 0
            || !fits
            || coded != (kind == EXCEPTION && has_code(vector))
            || coded && code > 0xffff
        {
            return None;
        }
        let software = kind == SOFTWARE_INTERRUPT
            || kind == PRIVILEGED_EXCEPTION
            || kind == SOFTWARE_EXCEPTION;
        Some(Self {
            information: information & (VALID | DELIVERS_CODE | KIND | 0xff),
            code: if coded { code } else { 0 },
            length: if software { length } else { 0 },
        })
    }

    #[verus_spec(r => ensures r == self.spec_information())]
    pub const fn information(self) -> u32 {
        self.information
    }

    pub const fn code(self) -> u32 {
        self.code
    }

    pub const fn length(self) -> u32 {
        self.length
    }

    pub const fn vector(self) -> u8 {
        (self.information & 0xff) as u8
    }

    pub const fn external(self) -> Option<u8> {
        if self.information & KIND == EXTERNAL {
            Some(self.vector())
        } else {
            None
        }
    }
}
