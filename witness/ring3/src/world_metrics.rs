use native_abi::metrics::{BYTES, Metrics};
use native_abi::ring::{Opcode, Submission};
use witness_rt::Data;

use crate::boot_program::{Failure, Session};

// Handle 0 names the caller's own world.
pub(super) fn read(session: &mut Session, data: &Data, world: u64) -> Result<Metrics, Failure> {
    let written = session
        .submit(Submission::about(Opcode::WorldMetrics, 0, world, 0).bytes(0, 0, BYTES as u32))?
        .value;
    let mut bytes = [0; BYTES];
    data.read(0, &mut bytes);
    Metrics::decode(&bytes)
        .filter(|_| written == BYTES as u64)
        .ok_or(Failure::Child)
}
