use extension_form::{
    Checked, Hook, Instruction as Form, MAX_PROGRAM_BYTES, Operation, check, ingress,
};

use crate::{EbpfError, Reason, translate};

type Slot = [u8; 8];

const EXIT: Slot = slot(0x95, 0, 0, 0, 0);

const fn slot(code: u8, to: u8, from: u8, offset: i16, immediate: i32) -> Slot {
    let [o0, o1] = offset.to_le_bytes();
    let [i0, i1, i2, i3] = immediate.to_le_bytes();
    [code, from << 4 | to, o0, o1, i0, i1, i2, i3]
}

const fn constant(to: u8, value: i32) -> Slot {
    slot(0xb7, to, 0, 0, value)
}

const fn wide(to: u8, value: u64) -> [Slot; 2] {
    [
        slot(0x18, to, 0, 0, value as i32),
        slot(0, 0, 0, 0, (value >> 32) as i32),
    ]
}

const fn refused(slot: usize, reason: Reason) -> Result<bool, EbpfError> {
    Err(EbpfError::Refused { slot, reason })
}

// Whether the translated filter passes the frame.
fn passes(ebpf: &[Slot], frame: &[u8]) -> Result<bool, EbpfError> {
    let mut program = [0; MAX_PROGRAM_BYTES];
    let length = translate(ebpf.as_flattened(), Hook::Ingress, &mut program)?;
    let checked = check(&program[..length], Hook::Ingress).expect("the checker takes the program");
    Ok(run(&checked, frame) == ingress::PASS.into())
}

fn run(program: &Checked<'_>, frame: &[u8]) -> u64 {
    let mut registers = [0u64; 8];
    let mut at = 0;
    loop {
        let instruction = program.instruction(at).expect("an instruction");
        at += 1;
        match instruction {
            Form::Constant { to, value } => registers[to.index()] = value.into(),
            Form::ConstantHigh { to, from, value } => {
                let low = registers[from.index()] as u32;
                registers[to.index()] = u64::from(value) << 32 | u64::from(low);
            }
            Form::Move { to, from } => registers[to.index()] = registers[from.index()],
            Form::Binary {
                operation,
                to,
                left,
                right,
            } => {
                let (left, right) = (registers[left.index()], registers[right.index()]);
                let count = u32::try_from(right).unwrap_or(u32::MAX);
                registers[to.index()] = match operation {
                    Operation::Add => left.wrapping_add(right),
                    Operation::Subtract => left.wrapping_sub(right),
                    Operation::Multiply => left.wrapping_mul(right),
                    Operation::And => left & right,
                    Operation::Or => left | right,
                    Operation::Xor => left ^ right,
                    Operation::ShiftLeft => left.checked_shl(count).unwrap_or(0),
                    Operation::ShiftRight => left.checked_shr(count).unwrap_or(0),
                    Operation::Equal => (left == right).into(),
                    Operation::Less => (left < right).into(),
                };
            }
            Form::Load {
                to,
                base,
                offset,
                width,
            } => {
                let start = registers[base.index()].saturating_add(offset.into());
                let bytes = usize::try_from(start)
                    .ok()
                    .and_then(|start| frame.get(start..)?.get(..width as usize));
                let Some(bytes) = bytes else {
                    return ingress::DROP.into();
                };
                registers[to.index()] = bytes
                    .iter()
                    .fold(0, |word, &byte| word << 8 | u64::from(byte));
            }
            Form::If { condition } if registers[condition.index()] == 0 => at = arm(program, at),
            Form::Else => at = arm(program, at),
            Form::If { .. } | Form::EndIf => {}
            Form::Decide { verdict } => return registers[verdict.index()],
            Form::DecideConstant { verdict } => return verdict.into(),
            other => panic!("{other:?} is not in a translated filter"),
        }
    }
}

// The instruction after the `else` or `end if` that closes the arm around `at`.
fn arm(program: &Checked<'_>, mut at: usize) -> usize {
    let mut open = 0;
    loop {
        let instruction = program.instruction(at).expect("the arm ends");
        at += 1;
        match instruction {
            Form::If { .. } => open += 1,
            Form::Else | Form::EndIf if open == 0 => return at,
            Form::EndIf => open -= 1,
            _ => {}
        }
    }
}

// Runs `code` on r1 and r2 and requires the result in r1.
fn computes(code: Slot, left: u64, right: u64, result: u64) {
    let [l0, l1] = wide(1, left);
    let [r0, r1] = wide(2, right);
    let [e0, e1] = wide(3, result);
    let program = [
        l0,
        l1,
        r0,
        r1,
        code,
        e0,
        e1,
        constant(0, 0),
        slot(0x5d, 1, 3, 1, 0),
        constant(0, 1),
        EXIT,
    ];
    assert_eq!(
        passes(&program, &[]),
        Ok(true),
        "{code:02x?} on {left:#x} and {right:#x}"
    );
}

#[test]
fn arithmetic_means_what_the_instruction_set_says() {
    const LEFT: u64 = 0x8123_4567_89ab_cdef;
    computes(slot(0x6f, 1, 2, 0, 0), LEFT, 68, LEFT << 4);
    computes(slot(0x7f, 1, 2, 0, 0), LEFT, 64, LEFT);
    computes(slot(0x6c, 1, 2, 0, 0), LEFT, 36, 0x9abc_def0);
    computes(slot(0x7c, 1, 2, 0, 0), LEFT, 36, 0x089a_bcde);
    computes(slot(0x77, 1, 0, 0, 65), LEFT, 0, LEFT >> 1);
    computes(slot(0x7c, 1, 1, 0, 0), LEFT, 0, 0x89ab_cdef >> 15);
    computes(slot(0x07, 1, 0, 0, -1), LEFT, 0, LEFT - 1);
    computes(slot(0x04, 1, 0, 0, -1), LEFT, 0, 0x89ab_cdee);
    computes(slot(0x47, 1, 0, 0, i32::MIN), 1, 0, 0xffff_ffff_8000_0001);
    computes(slot(0x44, 1, 0, 0, i32::MIN), 1, 0, 0x8000_0001);
    computes(slot(0x84, 1, 0, 0, 0), 1, 0, 0xffff_ffff);
    computes(slot(0xbc, 1, 2, 0, 0), 0, LEFT, 0x89ab_cdef);
    computes(slot(0xb4, 1, 0, 0, -1), LEFT, 0, 0xffff_ffff);
}

#[test]
fn a_branch_compares_its_own_width_and_each_side_keeps_its_own_registers() {
    let taken = |code: Slot, left: u64| {
        let [l0, l1] = wide(1, left);
        let program = [l0, l1, constant(0, 1), code, constant(0, 0), EXIT];
        passes(&program, &[]).expect("the branch translates")
    };
    let low = 1 << 32 | 5;
    assert!(taken(slot(0x16, 1, 0, 1, 5), low), "equal in the low half");
    assert!(!taken(slot(0x15, 1, 0, 1, 5), low), "not equal in full");
    assert!(taken(slot(0xa5, 1, 0, 1, -1), low), "a sign-extended bound");
    assert!(taken(slot(0x25, 1, 0, 1, 5), low), "greater in full");
    assert!(!taken(slot(0x26, 1, 0, 1, 5), low), "not in the low half");
    assert!(taken(slot(0x35, 1, 0, 1, 5), 5), "not less than itself");
    assert!(taken(slot(0xb5, 1, 0, 1, 5), 5), "not greater than itself");
    assert!(taken(slot(0x45, 1, 0, 1, 4), low), "a shared bit");
    assert!(!taken(slot(0x45, 1, 0, 1, 2), low), "no shared bit");

    // The byte chooses the value that both sides then double and compare in the same instructions.
    let join = [
        slot(0xbf, 6, 1, 0, 0),
        slot(0x30, 0, 0, 0, 0),
        constant(7, 10),
        slot(0x15, 0, 0, 1, 0),
        constant(7, 20),
        slot(0x0f, 7, 7, 0, 0),
        constant(0, 1),
        slot(0x15, 7, 0, 1, 40),
        constant(0, 0),
        EXIT,
    ];
    assert_eq!(passes(&join, &[0]), Ok(false), "the jump skips the 20");
    assert_eq!(passes(&join, &[1]), Ok(true), "the other side takes it");
    assert_eq!(passes(&join, &[]), Ok(false), "no byte ends the program");

    let at_index = [
        slot(0xbf, 6, 1, 0, 0),
        slot(0x30, 0, 0, 0, 0),
        slot(0x50, 0, 0, 0, 1),
        EXIT,
    ];
    assert_eq!(passes(&at_index, &[1, 9, 0]), Ok(false), "byte 2 is zero");
    assert_eq!(passes(&at_index, &[1, 0, 5]), Ok(true), "byte 2 is not");
    assert_eq!(passes(&at_index, &[9]), Ok(false), "byte 10 is outside");
}

#[test]
fn a_read_of_nothing_a_backward_jump_and_an_endless_copy_are_refused() {
    let packet = slot(0xbf, 6, 1, 0, 0);
    let load = slot(0x30, 0, 0, 0, 0);
    let use_after_load = [packet, constant(3, 1), load, slot(0xbf, 0, 3, 0, 0), EXIT];
    assert_eq!(
        passes(&use_after_load, &[1]),
        refused(3, Reason::Unwritten),
        "a load clobbers r3"
    );
    let one_side = [
        packet,
        load,
        slot(0x15, 0, 0, 1, 0),
        constant(7, 1),
        slot(0xbf, 0, 7, 0, 0),
        EXIT,
    ];
    assert_eq!(
        passes(&one_side, &[1]),
        refused(4, Reason::Unwritten),
        "only one side writes r7"
    );
    assert_eq!(
        passes(&[slot(0xbf, 0, 1, 0, 0), EXIT], &[]),
        refused(1, Reason::ContextPointer),
        "the context pointer as a verdict"
    );
    assert_eq!(
        passes(&[constant(0, 1), slot(0x05, 0, 0, -1, 0), EXIT], &[]),
        refused(1, Reason::Target),
        "a jump to itself"
    );
    let [first, second] = wide(1, 1);
    let into = [constant(0, 1), slot(0x05, 0, 0, 1, 0), first, second, EXIT];
    assert_eq!(
        passes(&into, &[]),
        refused(1, Reason::Target),
        "a jump into the second half of a constant"
    );

    // Four choices lead to sixteen copies of what follows them.
    let mut ways = vec![packet, load, constant(7, 0)];
    ways.extend([slot(0x15, 0, 0, 1, 1), constant(7, 1)].repeat(4));
    ways.extend([slot(0x0f, 7, 7, 0, 0)].repeat(100));
    ways.push(EXIT);
    assert!(
        matches!(
            passes(&ways, &[1]),
            Err(EbpfError::Refused {
                reason: Reason::TooLong,
                ..
            })
        ),
        "more copies than a program can hold"
    );
}
