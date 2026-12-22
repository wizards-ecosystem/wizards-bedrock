const QUANTUM: usize = 32 * 1024;
// A shorter frame or message costs the card and the stack nearly as much as this.
const LEAST: usize = 256;
pub(super) const REQUEST: usize = 4096;
const _: () = assert!(
    REQUEST < QUANTUM,
    "one charge can outlast the credit of the next turn"
);

// What a tenant may still take in its turn, in bytes. Below zero is a debt to the next turn.
#[derive(Default)]
pub(super) struct Share(i64);

impl Share {
    // Starts a turn, or goes on with one that was cut short before `rest`.
    pub(super) const fn begin(&mut self) {
        if self.is_spent() {
            self.0 += QUANTUM as i64;
        }
    }

    pub(super) fn charge(&mut self, bytes: usize) {
        self.0 -= bytes.max(LEAST) as i64;
    }

    pub(super) const fn is_spent(&self) -> bool {
        self.0 <= 0
    }

    // Ends a turn. Credit it had no use for is not saved up.
    pub(super) fn rest(&mut self) {
        self.0 = self.0.min(0);
    }
}
