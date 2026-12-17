use boot_record::{Record, Verdict};
use wost::arch::current::vmx;
use wost::sync::{Leaf, SpinLock};

use crate::arch::current::debug_exit;
use crate::thread::{self, ThreadContext};
use crate::world::{self, registry};
use crate::{error, info};

static RESULT: SpinLock<Leaf, Option<Result<(), vmx::Failure>>> = SpinLock::new(None);

pub(crate) fn run(context: &mut ThreadContext) {
    info!("vmx-smoke: image marker v1");
    let vcpu = world::root()
        .and_then(registry::hold)
        .ok_or(vmx::Failure::NoMemory)
        .and_then(|root| vmx::Vcpu::new(context, root.arena()));
    let vcpu = match vcpu {
        Ok(vcpu) => vcpu,
        Err(reason) => {
            error!("vmx-smoke: {reason}");
            report(false);
            return;
        }
    };
    *RESULT.lock_leaf() = None;
    if let Err(reason) = thread::spawn_virtual(context, "vmx-smoke", guest, vcpu) {
        error!("vmx-smoke: {reason}");
        report(false);
        return;
    }
    let result = loop {
        if let Some(result) = RESULT.lock_leaf().take() {
            break result;
        }
        thread::yield_now(context);
    };
    let passed = result.is_ok();
    match result {
        Ok(()) => info!("vmx-smoke: real-mode and long-mode exits verified"),
        Err(reason) => error!("vmx-smoke: {reason}"),
    }
    report(passed);
}

fn guest(context: &mut ThreadContext, _: usize) {
    let vcpu = thread::take_virtual_processor();
    let result = vcpu.smoke(context);
    *RESULT.lock_leaf() = Some(result);
}

fn report(passed: bool) {
    info!(
        "{}",
        Record::Verdict(Verdict {
            passed: usize::from(passed),
            failed: usize::from(!passed),
            expected: 1,
        })
    );
    debug_exit::report(debug_exit::Verdict::from_passed(passed));
    assert!(passed, "VMX smoke failed");
}
