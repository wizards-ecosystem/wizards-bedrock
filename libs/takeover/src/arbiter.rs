// Drawn at random at each boot, so a machine that restarts is another machine.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Identity(pub [u8; 16]);

// Term 0 is never granted, so asking for it only asks who holds the current one.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Ask {
    pub term: u64,
    pub asker: Identity,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Grant {
    pub term: u64,
    pub holder: Identity,
}

// Not `Clone`: two copies would grant one term twice.
#[derive(PartialEq, Eq, Debug, Default)]
pub struct Arbiter {
    granted: Option<Grant>,
}

impl Arbiter {
    // The first to ask for the term after the current one gets it. Every asker is told the newest
    // grant, so an answer that was lost is had again by asking again.
    pub fn ask(&mut self, ask: Ask) -> Option<Grant> {
        let next = match self.granted {
            None => Some(1),
            Some(grant) => grant.term.checked_add(1),
        };
        if next == Some(ask.term) {
            self.granted = Some(Grant {
                term: ask.term,
                holder: ask.asker,
            });
        }
        self.granted
    }
}
