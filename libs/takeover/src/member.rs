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

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Was {
    Primary(Pair),
    Standby { held: u64 },
}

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
    },
    Joining {
        term: u64,
        held: Option<u64>,
        floor: Option<u64>,
    },
    Following {
        term: u64,
        held: u64,
    },
    // Asks for the term after `term` until the arbiter's answer ends the role.
    Claiming {
        term: u64,
        was: Was,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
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

    // What to send the arbiter. Outside `Founding` and `Claiming` it is only a question.
    pub const fn ask(&self) -> Ask {
        let term = match self.role {
            Role::Founding => 1,
            Role::Claiming { term, .. } => term.saturating_add(1),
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
        // The last value is what the holder of the next term would have to hold.
        let (term, released) = match self.role {
            Role::Founding => (0, Some(0)),
            Role::Claiming {
                term,
                was: Was::Primary(pair),
            } => (term, Some(pair.released)),
            Role::Claiming {
                term,
                was: Was::Standby { held },
            } => (term, Some(held)),
            Role::Idle { least: term }
            | Role::Alone { term, .. }
            | Role::Paired { term, .. }
            | Role::Joining { term, .. }
            | Role::Following { term, .. } => (term, None),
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
            Role::Alone { term, .. }
            | Role::Paired { term, .. }
            | Role::Claiming {
                term,
                was: Was::Primary(_),
            } => Some(Grant {
                term,
                holder: self.me,
            }),
            _ => None,
        }
    }

    // Whether a frame that depends on the log up to `position` may go out now.
    #[must_use]
    pub const fn release(&mut self, position: u64) -> bool {
        match self.role {
            Role::Alone { term, released } => {
                self.role = Role::Alone {
                    term,
                    released: later(released, position),
                };
                true
            }
            Role::Paired { term, pair } if position <= pair.held => {
                self.role = Role::Paired {
                    term,
                    pair: pair.after_release(position),
                };
                true
            }
            Role::Claiming {
                term,
                was: Was::Primary(pair),
            } if position <= pair.held => {
                self.role = Role::Claiming {
                    term,
                    was: Was::Primary(pair.after_release(position)),
                };
                true
            }
            _ => false,
        }
    }

    // From here on frames wait for this standby. Only a claim ends it, so call it before the
    // standby is told.
    #[must_use]
    pub fn pair(&mut self, standby: Identity) -> bool {
        match self.role {
            Role::Alone { term, released } if standby != self.me => {
                self.role = Role::Paired {
                    term,
                    pair: Pair {
                        standby,
                        held: 0,
                        released,
                    },
                };
                true
            }
            _ => false,
        }
    }

    // What to tell the standby, as often as wanted.
    pub const fn pairing(&self) -> Option<Pairing> {
        match self.role {
            Role::Paired { term, pair } => Some(Pairing {
                term,
                standby: pair.standby,
                floor: pair.released,
            }),
            _ => None,
        }
    }

    #[must_use]
    pub fn acknowledged(&mut self, message: Acknowledgement) -> bool {
        match self.role {
            Role::Paired { term, pair }
                if message.term == term && message.standby == pair.standby =>
            {
                self.role = Role::Paired {
                    term,
                    pair: pair.after_acknowledgement(message.held),
                };
                true
            }
            Role::Claiming {
                term,
                was: Was::Primary(pair),
            } if message.term == term && message.standby == pair.standby => {
                self.role = Role::Claiming {
                    term,
                    was: Was::Primary(pair.after_acknowledgement(message.held)),
                };
                true
            }
            _ => false,
        }
    }

    #[must_use]
    pub fn join(&mut self, holder: Grant) -> bool {
        match self.role {
            Role::Idle { least } if holder.term >= least && holder.holder != self.me => {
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
            Role::Following { term, held } if term == of_term => {
                self.role = Role::Following {
                    term,
                    held: later(held, position),
                };
                true
            }
            _ => false,
        }
    }

    // What to send the primary. A machine that has claimed has none.
    pub const fn acknowledgement(&self) -> Option<Acknowledgement> {
        match self.role {
            Role::Joining {
                term,
                held: Some(held),
                ..
            }
            | Role::Following { term, held } => Some(Acknowledgement {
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
        let (term, was) = match self.role {
            Role::Paired { term, pair } => (term, Was::Primary(pair)),
            Role::Following { term, held } => (term, Was::Standby { held }),
            _ => return false,
        };
        self.role = Role::Claiming { term, was };
        true
    }
}

impl Pair {
    const fn after_release(self, position: u64) -> Self {
        Self {
            released: later(self.released, position),
            ..self
        }
    }

    const fn after_acknowledgement(self, held: u64) -> Self {
        Self {
            held: later(self.held, held),
            ..self
        }
    }
}

const fn standby(term: u64, held: Option<u64>, floor: Option<u64>) -> Role {
    match (held, floor) {
        (Some(held), Some(floor)) if held >= floor => Role::Following { term, held },
        _ => Role::Joining { term, held, floor },
    }
}

const fn later(first: u64, second: u64) -> u64 {
    if first < second { second } else { first }
}
