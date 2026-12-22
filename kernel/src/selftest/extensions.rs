use extension_form::{Assembler, Hook, Instruction, Operation, RegisterType, rights};
use native_abi::Rights;
use native_abi::ring::status;
use wost::arch::current::extension::RIGHTS_WORDS;
use wost::arch::current::paging;
use wost::mm;
use x86_paging::{Flags, PAGE_SIZE};

use crate::extension;
use crate::thread::ThreadContext;
use crate::world::{self, World, registry};

const fn policy(program: &mut [u8]) -> usize {
    let mut assembler = Assembler::new(program, Hook::Rights);
    let asked = assembler.register(RegisterType::Word);
    let limit = assembler.register(RegisterType::Word);
    let within = assembler.register(RegisterType::Flag);
    assembler.push(Instruction::Input {
        to: asked,
        word: rights::ASKED,
    });
    assembler.constant(limit, Rights::TRANSFER.bits() as u64 + 1);
    assembler.push(Instruction::Binary {
        operation: Operation::Less,
        to: within,
        left: asked,
        right: limit,
    });
    assembler.push(Instruction::If { condition: within });
    assembler.push(Instruction::DecideConstant {
        verdict: rights::ALLOW,
    });
    assembler.push(Instruction::Else);
    assembler.push(Instruction::DecideConstant {
        verdict: rights::REFUSE,
    });
    assembler.push(Instruction::EndIf);
    match assembler.finish() {
        Ok(length) => length,
        Err(_) => panic!("the self-test's policy does not check"),
    }
}

fn is_sealed_code(entry: u64) -> bool {
    let Some((physical, flags)) = paging::translate(entry) else {
        return false;
    };
    let alias = mm::direct_map()
        .and_then(|direct| direct.virtual_address(physical.get()))
        .and_then(paging::translate);
    let barred = Flags::WRITABLE.union(Flags::USER).union(Flags::NO_EXECUTE);
    flags.intersection(barred) == Flags::NONE
        && paging::translate(entry + PAGE_SIZE).is_none()
        && alias.is_some_and(|(alias, flags)| {
            alias == physical
                && !flags.contains(Flags::WRITABLE)
                && flags.contains(Flags::NO_EXECUTE)
        })
}

pub(super) fn checked_code_runs_only_in_its_place(context: &mut ThreadContext) -> bool {
    let Some(world) = world::root().and_then(registry::hold) else {
        return false;
    };
    let mut program = [0; 128];
    let length = policy(&mut program);
    runs_and_goes(context, &world, &program[..length])
        && extension::load(context, &world, world.node(), &program[..length - 1]).err()
            == Some(status::DENIED)
}

fn runs_and_goes(context: &mut ThreadContext, world: &World, program: &[u8]) -> bool {
    let Ok(local) = extension::load(context, world, world.node(), program) else {
        return false;
    };
    let ran = world.extensions.pool.hold(local).and_then(|extension| {
        let code = extension.code();
        let asks = |asked: Rights| {
            let mut words = [0; RIGHTS_WORDS];
            words[rights::ASKED as usize] = u64::from(asked.bits());
            code.decide_rights(&words)
        };
        let decided = asks(Rights::TRANSFER) && !asks(Rights::EXECUTE);
        (decided && is_sealed_code(code.entry())).then_some(code.entry())
    });
    extension::release(world, local);
    ran.is_some_and(|entry| paging::translate(entry).is_none())
}
