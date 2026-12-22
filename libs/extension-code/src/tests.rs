use extension_form::{
    Assembler, Hook, Instruction, Operation, RegisterType, Width, check, ingress,
};

use crate::emit;
use crate::encoder::{Arithmetic, Condition, Encoder};
use crate::register::{MachineRegister, VALUE};

type Line = (&'static str, &'static [u8]);

fn assert_code(code: &[u8], expected: &[Line]) {
    let mut at = 0;
    for (text, bytes) in expected {
        assert_eq!(
            code.get(at..at + bytes.len()),
            Some(*bytes),
            "{text} at {at}"
        );
        at += bytes.len();
    }
    assert_eq!(code.len(), at, "nothing follows the last instruction");
}

#[test]
fn registers_with_special_encodings_and_a_backward_branch() {
    let mut code = [0; 64];
    let mut encoder = Encoder::new(&mut code);
    let start = encoder.here();
    encoder.arithmetic(Arithmetic::Add, MachineRegister::R12, MachineRegister::R13);
    encoder.arithmetic(Arithmetic::Subtract, VALUE, MachineRegister::R12);
    encoder.multiply(MachineRegister::R13, MachineRegister::R8);
    encoder.load_context(MachineRegister::R12, 4);
    encoder.load_frame_at_value(MachineRegister::R13, Width::Eight);
    encoder.swap_bytes(MachineRegister::R13, Width::Eight);
    encoder.set_stack_word(56, 256);
    encoder.decrement_stack_word(56);
    let again = encoder.jump_if(Condition::NotEqual);
    encoder.point(again, start);
    let length = encoder.finish().expect("the code fits");
    assert_code(
        &code[..length],
        &[
            ("add r12, r13", &[0x4D, 0x01, 0xEC]),
            ("sub rax, r12", &[0x4C, 0x29, 0xE0]),
            ("imul r13, r8", &[0x4D, 0x0F, 0xAF, 0xE8]),
            ("mov r12, [rdi + 32]", &[0x4C, 0x8B, 0xA7, 32, 0, 0, 0]),
            ("mov r13, [rsi + rax]", &[0x4C, 0x8B, 0x2C, 0x06]),
            ("bswap r13", &[0x49, 0x0F, 0xCD]),
            (
                "mov qword [rsp + 56], 256",
                &[0x48, 0xC7, 0x44, 0x24, 56, 0, 1, 0, 0],
            ),
            ("dec qword [rsp + 56]", &[0x48, 0xFF, 0x4C, 0x24, 56]),
            ("jne start", &[0x0F, 0x85, 0xD4, 0xFF, 0xFF, 0xFF]),
        ],
    );
}

#[test]
fn a_filter_becomes_exactly_these_bytes() {
    let mut program = [0; 128];
    let mut assembler = Assembler::new(&mut program, Hook::Ingress);
    let kind = assembler.register(RegisterType::Word);
    let wanted = assembler.register(RegisterType::Word);
    let same = assembler.register(RegisterType::Flag);
    assembler.push(Instruction::Constant {
        to: kind,
        value: 12,
    });
    assembler.push(Instruction::Load {
        to: kind,
        base: kind,
        offset: 0x8000_0000,
        width: Width::Two,
    });
    assembler.push(Instruction::Constant {
        to: wanted,
        value: 0x0800,
    });
    assembler.push(Instruction::Binary {
        operation: Operation::Equal,
        to: same,
        left: kind,
        right: wanted,
    });
    assembler.push(Instruction::If { condition: same });
    assembler.push(Instruction::DecideConstant {
        verdict: ingress::PASS,
    });
    assembler.push(Instruction::Else);
    assembler.push(Instruction::Decide { verdict: kind });
    assembler.push(Instruction::EndIf);
    let length = assembler.finish().expect("the program is well formed");
    let checked = check(&program[..length], Hook::Ingress).expect("the program is accepted");
    let mut code = [0; 256];
    let length = emit(&checked, 0x0102_0304, &mut code)
        .expect("the code fits")
        .length();
    assert!(
        code[length..].iter().all(|&byte| byte == 0xCC),
        "traps fill the rest"
    );
    assert_code(
        &code[..length],
        &[
            ("push r12", &[0x41, 0x54]),
            ("push r13", &[0x41, 0x55]),
            ("push r14", &[0x41, 0x56]),
            ("push r15", &[0x41, 0x57]),
            ("sub rsp, 72", &[0x48, 0x83, 0xEC, 72]),
            ("jmp body", &[0xE9, 20, 0, 0, 0]),
            ("closed: mov eax, 0", &[0x40, 0xB8, 0, 0, 0, 0]),
            ("leave: add rsp, 72", &[0x48, 0x83, 0xC4, 72]),
            ("pop r15", &[0x41, 0x5F]),
            ("pop r14", &[0x41, 0x5E]),
            ("pop r13", &[0x41, 0x5D]),
            ("pop r12", &[0x41, 0x5C]),
            ("ret", &[0xC3]),
            ("trap", &[0xCC]),
            ("body: mov r8d, 12 ^ blind", &[0x41, 0xB8, 8, 3, 2, 1]),
            ("xor r8d, blind", &[0x41, 0x81, 0xF0, 4, 3, 2, 1]),
            ("mov rax, r8", &[0x4C, 0x89, 0xC0]),
            ("mov ecx, 0x80000000 ^ blind", &[0x40, 0xB9, 4, 3, 2, 0x81]),
            ("xor ecx, blind", &[0x40, 0x81, 0xF1, 4, 3, 2, 1]),
            ("add rax, rcx", &[0x48, 0x01, 0xC8]),
            ("jb closed", &[0x0F, 0x82, 0xC6, 0xFF, 0xFF, 0xFF]),
            ("cmp rax, rdx", &[0x48, 0x39, 0xD0]),
            ("jae closed", &[0x0F, 0x83, 0xBD, 0xFF, 0xFF, 0xFF]),
            ("sbb rcx, rcx", &[0x48, 0x19, 0xC9]),
            ("and rax, rcx", &[0x48, 0x21, 0xC8]),
            ("lea rcx, [rax + 2]", &[0x48, 0x8D, 0x48, 2]),
            ("cmp rdx, rcx", &[0x48, 0x39, 0xCA]),
            ("jb closed", &[0x0F, 0x82, 0xAA, 0xFF, 0xFF, 0xFF]),
            ("sbb rcx, rcx", &[0x48, 0x19, 0xC9]),
            ("not rcx", &[0x48, 0xF7, 0xD1]),
            ("and rax, rcx", &[0x48, 0x21, 0xC8]),
            (
                "movzx r8d, word [rsi + rax]",
                &[0x44, 0x0F, 0xB7, 0x04, 0x06],
            ),
            ("rol r8w, 8", &[0x66, 0x41, 0xC1, 0xC0, 8]),
            ("mov r9d, 0x800 ^ blind", &[0x41, 0xB9, 4, 0x0B, 2, 1]),
            ("xor r9d, blind", &[0x41, 0x81, 0xF1, 4, 3, 2, 1]),
            ("cmp r8, r9", &[0x4D, 0x39, 0xC8]),
            ("sete al", &[0x40, 0x0F, 0x94, 0xC0]),
            ("movzx r10d, al", &[0x44, 0x0F, 0xB6, 0xD0]),
            ("test r10, r10", &[0x4D, 0x85, 0xD2]),
            ("je else", &[0x0F, 0x84, 17, 0, 0, 0]),
            ("mov eax, 1", &[0x40, 0xB8, 1, 0, 0, 0]),
            ("jmp leave", &[0xE9, 0x71, 0xFF, 0xFF, 0xFF]),
            ("trap", &[0xCC]),
            ("jmp end", &[0xE9, 22, 0, 0, 0]),
            ("else: mov rax, r8", &[0x4C, 0x89, 0xC0]),
            ("cmp rax, 2", &[0x48, 0x81, 0xF8, 2, 0, 0, 0]),
            ("jae closed", &[0x0F, 0x83, 0x55, 0xFF, 0xFF, 0xFF]),
            ("jmp leave", &[0xE9, 0x56, 0xFF, 0xFF, 0xFF]),
            ("trap", &[0xCC]),
            ("end: trap", &[0xCC]),
        ],
    );
}
