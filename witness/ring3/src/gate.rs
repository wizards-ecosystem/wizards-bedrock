use native_abi::Call;
use native_abi::ring::Opcode;

use crate::boot_program::Failure;

// A call that answers a count, or a negative status that `opcode` names in the failure.
pub(super) fn call(call: Call, opcode: Opcode, arguments: [u64; 5]) -> Result<u64, Failure> {
    let answer = witness_rt::call_with(call, arguments).cast_signed();
    if answer < 0 {
        return Err(Failure::Refused(opcode, answer.unsigned_abs() as u32));
    }
    Ok(answer.cast_unsigned())
}
