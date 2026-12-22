use native_abi::ring::Opcode;

use crate::boot_program::{BootProgram, Child, Failure};

impl BootProgram {
    pub(super) fn spawn(&mut self, child: Child) -> Result<u64, Failure> {
        let (process, endpoint) = self.spawn_connected(child)?;
        self.handle(Opcode::Close, endpoint)?;
        Ok(process)
    }
}
