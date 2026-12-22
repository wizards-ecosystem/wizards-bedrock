use crate::Instruction::{
    Binary, Constant, Decide, DecideConstant, Else, EndIf, EndRepeat, If, Input, Load, Move, Repeat,
};
use crate::{
    Assembler, FormError, Hook, Instruction, Operation, Register, RegisterType, Width, check,
    ingress, rights,
};

const HEADER: usize = 20;
const EFFECTS: usize = 6;
const LAST_TYPE: usize = 19;

const fn foreign_needs_allowance() -> ([u8; 128], usize) {
    let mut bytes = [0; 128];
    let mut program = Assembler::new(&mut bytes, Hook::Rights);
    let foreign = program.register(RegisterType::Word);
    let verdict = program.register(RegisterType::Word);
    let own = program.register(RegisterType::Flag);
    program.constant(verdict, 0);
    program.push(Input {
        to: foreign,
        word: rights::FOREIGN,
    });
    program.push(Binary {
        operation: Operation::Equal,
        to: own,
        left: foreign,
        right: verdict,
    });
    program.push(If { condition: own });
    program.push(DecideConstant {
        verdict: rights::ALLOW,
    });
    program.push(Else);
    program.push(Decide { verdict });
    program.push(EndIf);
    match program.finish() {
        Ok(length) => (bytes, length),
        Err(_) => panic!("the program is refused"),
    }
}

const FOREIGN: ([u8; 128], usize) = foreign_needs_allowance();

fn registers() -> (Register, Register, Register) {
    let mut unused = [0; HEADER];
    let mut program = Assembler::new(&mut unused, Hook::Ingress);
    (
        program.register(RegisterType::Word),
        program.register(RegisterType::Word),
        program.register(RegisterType::Flag),
    )
}

// Lays the bytes out by hand, because the assembler would refuse a bad program first.
fn checked(code: &[Instruction]) -> Result<(), FormError> {
    let mut bytes =
        b"WZXF\x01\x02\x03\x03\x00\x10\x00\x00\x01\x01\x02\x00\x00\x00\x00\x00".to_vec();
    for instruction in code {
        bytes.extend(instruction.encode());
    }
    check(&bytes, Hook::Ingress).map(|_| ())
}

fn branch(then: &[Instruction], other: &[Instruction]) -> Vec<Instruction> {
    let (word, _, flag) = registers();
    let mut code = vec![
        Constant { to: word, value: 7 },
        Binary {
            operation: Operation::Equal,
            to: flag,
            left: word,
            right: word,
        },
        If { condition: flag },
    ];
    code.extend(then);
    code.push(Else);
    code.extend(other);
    code.push(EndIf);
    code
}

#[test]
fn a_read_needs_a_write_on_every_path_that_reaches_it() {
    let (word, late, _) = registers();
    let copy = Move {
        to: word,
        from: late,
    };
    let write = Constant { to: late, value: 1 };
    let pass = DecideConstant {
        verdict: ingress::PASS,
    };
    let read = Decide { verdict: late };
    let read_after = |then: &[Instruction], other: &[Instruction]| {
        let mut code = branch(then, other);
        code.push(read);
        checked(&code)
    };
    assert_eq!(
        read_after(&[write], &[]),
        Err(FormError::Unwritten),
        "only the first arm writes"
    );
    assert_eq!(
        read_after(&[], &[write]),
        Err(FormError::Unwritten),
        "only the second arm writes"
    );
    assert_eq!(read_after(&[write], &[write]), Ok(()), "both arms write");
    assert_eq!(
        read_after(&[pass], &[write]),
        Ok(()),
        "the arm that does not write never reaches the read"
    );
    assert_eq!(
        checked(&[Repeat { count: 2 }, write, EndRepeat, read]),
        Ok(()),
        "a repeat body runs at least once"
    );
    assert_eq!(
        checked(&[Repeat { count: 2 }, copy, write, EndRepeat, read]),
        Err(FormError::Unwritten),
        "the first pass reads what a later instruction writes"
    );
}

#[test]
fn every_path_gives_the_verdict_exactly_once() {
    let drop = DecideConstant {
        verdict: ingress::DROP,
    };
    assert_eq!(checked(&[]), Err(FormError::NoVerdict), "an empty program");
    assert_eq!(
        checked(&branch(&[drop], &[])),
        Err(FormError::NoVerdict),
        "one arm falls off the end"
    );
    let mut twice = branch(&[drop], &[drop]);
    assert_eq!(checked(&twice), Ok(()), "both arms decide");
    twice.push(drop);
    assert_eq!(
        checked(&twice),
        Err(FormError::AfterVerdict),
        "an instruction no path reaches"
    );
    assert_eq!(
        checked(&[Repeat { count: 2 }, drop, EndRepeat, drop]),
        Err(FormError::VerdictInRepeat),
        "a body that always decides"
    );
    assert_eq!(
        checked(&[Repeat { count: 2 }, EndIf, drop]),
        Err(FormError::Unbalanced),
        "a repeat closed as an if"
    );
}

#[test]
fn a_cost_that_wraps_is_refused() {
    let (word, other, _) = registers();
    let load = Load {
        to: other,
        base: word,
        offset: 0,
        width: Width::One,
    };
    let copy = Move {
        to: word,
        from: word,
    };
    let padding = |cost: usize| {
        let mut code = vec![load; cost / 17];
        code.extend(vec![copy; cost % 17]);
        code
    };
    assert_eq!(load.cost(), 17, "the padding assumes the cost of a load");
    assert_eq!(copy.cost(), 1, "the padding assumes the cost of a move");

    // The outer body with its loop control costs 2^24, so 256 passes come to 2^32 exactly.
    let mut code = vec![Constant { to: word, value: 0 }, Repeat { count: 256 }];
    code.extend(padding(253));
    code.push(Repeat { count: 256 });
    code.extend(padding(252));
    code.push(Repeat { count: 256 });
    code.extend(padding(253));
    code.extend([EndRepeat, EndRepeat, EndRepeat]);
    code.push(DecideConstant {
        verdict: ingress::PASS,
    });
    assert_eq!(checked(&code), Err(FormError::Cost), "2^32 instructions");
}

#[test]
fn a_program_has_one_encoding_and_one_hook() {
    let (bytes, length) = FOREIGN;
    let program = &bytes[..length];
    let changed = |at: usize, value: u8| {
        let mut bytes = program.to_vec();
        bytes[at] = value;
        check(&bytes, Hook::Rights).map(|_| ())
    };
    assert!(check(program, Hook::Rights).is_ok(), "the program as built");
    assert_eq!(
        check(program, Hook::Ingress).map(|_| ()),
        Err(FormError::WrongHook),
        "a program for another hook"
    );
    assert_eq!(
        changed(HEADER + 3, 1),
        Err(FormError::Instruction),
        "an unused operand is set"
    );
    assert_eq!(
        changed(LAST_TYPE, 1),
        Err(FormError::Header),
        "a register past the count has a type"
    );
    assert_eq!(
        changed(EFFECTS, 0x81),
        Err(FormError::Header),
        "a reserved effect bit is set"
    );
    assert_eq!(
        changed(EFFECTS, 3),
        Err(FormError::Effect),
        "an effect the hook does not admit"
    );
    assert_eq!(
        check(&program[..length - 1], Hook::Rights).map(|_| ()),
        Err(FormError::Length),
        "a partial instruction"
    );
}
