use native_abi::Call;

use crate::boot_program::Failure;

pub(super) fn wait(after: u64, deadline: u64) -> u64 {
    witness_rt::call_with(Call::EventWait, [after, deadline, 0, 0, 0])
}

pub(super) fn signal() -> u64 {
    witness_rt::call(Call::EventSignal, 0)
}

pub(super) fn until(timeout: u64, ready: impl Fn() -> bool) -> Result<(), Failure> {
    let deadline = witness_rt::call(Call::Uptime, 0).saturating_add(timeout);
    let mut observed = 0;
    while !ready() {
        observed = wait(observed, deadline);
        if observed.cast_signed() <= 0 {
            return Err(Failure::Child);
        }
    }
    Ok(())
}
