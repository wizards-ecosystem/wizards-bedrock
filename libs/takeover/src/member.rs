use crate::{Ask, Grant, Identity};

// Every position is one of the endless log and the end of a whole record.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Acknowledgement {
    pub term: u64,
    pub standby: Identity,
    pub held: u64,
}

// The standby may claim once it holds the log up to `floor`: frames that left while the primary
// was alone depend on it, and no acknowledgement held them back.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Pairing {
    pub term: u64,
    pub standby: Identity,
    pub floor: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Pair {
    pub standby: Identity,
    pub held: u64,
    pub released: u64,
}

// `claims` says that the machine asks for the term after `term`. Nothing but a later grant ends it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Role {
    // Asks for term 1, as every machine does first.
    Founding,
    // Holds no world that may answer. It may join the holder of term `least` or a later one.
    Idle {
        least: u64,
    },
    Alone {
        term: u64,
        released: u64,
    },
    Paired {
        term: u64,
        pair: Pair,
        claims: bool,
    },
    Joining {
        term: u64,
        held: Option<u64>,
        floor: Option<u64>,
    },
    Following {
        term: u64,
        held: u64,
        claims: bool,
    },
}

// Not `Clone`: a second copy would release by what the first one no longer may.
#[derive(PartialEq, Eq, Debug)]
pub struct Member {
    me: Identity,
    role: Role,
}

impl Member {
    pub const fn new(me: Identity) -> Self {
        Self {
            me,
            role: Role::Founding,
        }
    }

    pub const fn role(&self) -> Role {
        self.role
    }

    // What to send the arbiter. Without a claim it is only a question.
    pub const fn ask(&self) -> Ask {
        let term = match self.role {
            Role::Founding => 1,
            Role::Paired {
                term, claims: true, ..
            }
            | Role::Following {
                term, claims: true, ..
            } => term.saturating_add(1),
            _ => 0,
        };
        Ask {
            term,
            asker: self.me,
        }
    }

    // Takes the arbiter's answer, or the word of a primary about its own grant. A role in an older
    // term ends here: with the next term for the one that asked, else with the loss of its world.
    pub fn learn(&mut self, grant: Grant) {
        // The last value is the highest position that anything let out may depend on.
        let (term, released) = match self.role {
            Role::Founding => (0, Some(0)),
            Role::Paired { term, pair, .. } => (term, Some(pair.released)),
            Role::Following { term, held, .. } => (term, Some(held)),
            Role::Idle { least: term } | Role::Alone { term, .. } | Role::Joining { term, .. } => {
                (term, None)
            }
        };
        if grant.term <= term {
            return;
        }
        if grant.holder != self.me {
            self.role = Role::Idle { least: grant.term };
        } else if let Some(released) = released {
            self.role = Role::Alone {
                term: grant.term,
                released,
            };
        }
    }

    // This machine's own grant, for the one that joins and as a sign of life.
    pub const fn grant(&self) -> Option<Grant> {
        match self.role {
            Role::Alone { term, .. } | Role::Paired { term, .. } => Some(Grant {
                term,
                holder: self.me,
            }),
            _ => None,
        }
    }

    // Whether a frame that depends on the log up to `position` may go out now.
    #[must_use]
    pub const fn release(&mut self, position: u64) -> bool {
        match &mut self.role {
            Role::Alone { released, .. } => {
                *released = later(*released, position);
                true
            }
            Role::Paired { pair, .. } if position <= pair.held => {
                pair.released = later(pair.released, position);
                true
            }
            _ => false,
        }
    }

    // From here on frames wait for this standby, for the rest of the term, so call it before the
    // standby is told.
    #[must_use]
    pub const fn pair(&mut self, standby: Identity) -> bool {
        let Role::Alone { term, released } = self.role else {
            return false;
        };
        self.role = Role::Paired {
            term,
            pair: Pair {
                standby,
                held: 0,
                released,
            },
            claims: false,
        };
        true
    }

    // What to tell the standby, as often as wanted.
    pub const fn pairing(&self) -> Option<Pairing> {
        match self.role {
            Role::Paired { term, pair, .. } => Some(Pairing {
                term,
                standby: pair.standby,
                floor: pair.released,
            }),
            _ => None,
        }
    }

    #[must_use]
    pub fn acknowledged(&mut self, message: Acknowledgement) -> bool {
        match &mut self.role {
            Role::Paired { term, pair, .. }
                if message.term == *term && message.standby == pair.standby =>
            {
                pair.held = later(pair.held, message.held);
                true
            }
            _ => false,
        }
    }

    #[must_use]
    pub const fn join(&mut self, holder: Grant) -> bool {
        match self.role {
            Role::Idle { least } if holder.term >= least => {
                self.role = Role::Joining {
                    term: holder.term,
                    held: None,
                    floor: None,
                };
                true
            }
            _ => false,
        }
    }

    // Says that this machine has a whole snapshot of the term's world, the `Start` record that
    // names it and every record from there to `position`, and will not lose them while it runs.
    #[must_use]
    pub const fn hold(&mut self, of_term: u64, position: u64) -> bool {
        match self.role {
            Role::Joining { term, held, floor } if term == of_term => {
                let held = match held {
                    Some(held) => later(held, position),
                    None => position,
                };
                self.role = standby(term, Some(held), floor);
                true
            }
            Role::Following { term, held, claims } if term == of_term => {
                self.role = Role::Following {
                    term,
                    held: later(held, position),
                    claims,
                };
                true
            }
            _ => false,
        }
    }

    // What to send the primary, also while this machine claims.
    pub const fn acknowledgement(&self) -> Option<Acknowledgement> {
        match self.role {
            Role::Joining {
                term,
                held: Some(held),
                ..
            }
            | Role::Following { term, held, .. } => Some(Acknowledgement {
                term,
                standby: self.me,
                held,
            }),
            _ => None,
        }
    }

    #[must_use]
    pub fn follow(&mut self, message: Pairing) -> bool {
        match self.role {
            Role::Joining { term, held, .. }
                if message.term == term && message.standby == self.me =>
            {
                self.role = standby(term, held, Some(message.floor));
                true
            }
            _ => false,
        }
    }

    #[must_use]
    pub const fn claim(&mut self) -> bool {
        match &mut self.role {
            Role::Paired { claims, .. } | Role::Following { claims, .. } => {
                *claims = true;
                true
            }
            _ => false,
        }
    }
}

const fn standby(term: u64, held: Option<u64>, floor: Option<u64>) -> Role {
    match (held, floor) {
        (Some(held), Some(floor)) if held >= floor => Role::Following {
            term,
            held,
            claims: false,
        },
        _ => Role::Joining { term, held, floor },
    }
}

const fn later(first: u64, second: u64) -> u64 {
    if first < second { second } else { first }
}
