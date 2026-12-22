use crate::round_trip::SECOND_NS;
use crate::wire::ethernet::MacAddress;
use crate::wire::ipv4::Ipv4Address;

const ENTRIES: usize = 32;
// Forged addresses that a program answers must not fill the table and push out real neighbours.
const ASKING: usize = ENTRIES / 2;
const LIFE_NS: u64 = 60 * SECOND_NS;
const REQUEST_PERIOD_NS: u64 = SECOND_NS;
const REQUESTS: u8 = 3;
const UNREACHABLE_NS: u64 = 5 * SECOND_NS;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum State {
    // The hint is the address of an expired answer, or what the neighbour said of itself. It is used
    // until the neighbour answers or the asking ends.
    Asking {
        hint: Option<MacAddress>,
        act_at: u64,
        requests: u8,
    },
    Answered {
        hardware: MacAddress,
        until: u64,
    },
    // Told by a request addressed to us, which anyone on the link can forge.
    Heard {
        hardware: MacAddress,
        until: u64,
    },
    Unreachable {
        until: u64,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Neighbor {
    address: Ipv4Address,
    state: State,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Resolution {
    Known(MacAddress),
    // Ends with an answer or a `GaveUp`.
    Waiting,
    Unreachable,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Step {
    Ask(Ipv4Address),
    GaveUp,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Neighbors {
    entries: [Option<Neighbor>; ENTRIES],
    step_at: Option<u64>,
}

impl Neighbors {
    pub(crate) const EMPTY: Self = Self {
        entries: [None; ENTRIES],
        step_at: None,
    };

    pub(crate) const fn next_deadline(&self) -> Option<u64> {
        self.step_at
    }

    pub(crate) fn resolve(&mut self, now: u64, address: Ipv4Address) -> Resolution {
        let held = self.find(address).and_then(|slot| *slot);
        let hint = match held.map(|held| held.state) {
            Some(State::Answered { hardware, until }) if now < until => {
                return Resolution::Known(hardware);
            }
            Some(State::Unreachable { until }) if now < until => return Resolution::Unreachable,
            Some(State::Asking { hint, .. }) => {
                return hint.map_or(Resolution::Waiting, Resolution::Known);
            }
            Some(State::Heard { hardware, until }) if now < until => Some(hardware),
            Some(State::Answered { hardware, .. }) => Some(hardware),
            _ => None,
        };
        let asking = self
            .entries
            .iter()
            .flatten()
            .filter(|held| matches!(held.state, State::Asking { .. }))
            .count();
        let slot = if asking >= ASKING {
            None
        } else if held.is_some() {
            self.find(address)
        } else {
            self.entries
                .iter_mut()
                .min_by_key(|slot| slot.map(|held| held.state.worth()))
                .filter(|slot| !slot.is_some_and(|held| matches!(held.state, State::Asking { .. })))
        };
        let Some(slot) = slot else {
            return Resolution::Unreachable;
        };
        *slot = Some(Neighbor {
            address,
            state: State::Asking {
                hint,
                act_at: now,
                requests: 0,
            },
        });
        self.step_at = Some(now);
        hint.map_or(Resolution::Waiting, Resolution::Known)
    }

    // True when the reply answers a request of ours.
    pub(crate) fn answer(&mut self, now: u64, address: Ipv4Address, hardware: MacAddress) -> bool {
        let Some(Some(held)) = self.find(address) else {
            return false;
        };
        let asked = matches!(held.state, State::Asking { requests: 1.., .. });
        if asked {
            held.state = State::Answered {
                hardware,
                until: now.saturating_add(LIFE_NS),
            };
        }
        asked
    }

    // Never displaces what we asked for, and the first use asks, so a forgery does not last.
    pub(crate) fn hear(&mut self, now: u64, address: Ipv4Address, hardware: MacAddress) {
        let slot = if self.find(address).is_some() {
            self.find(address).filter(|slot| {
                slot.is_some_and(
                    |held| matches!(held.state, State::Heard { until, .. } if until <= now),
                )
            })
        } else {
            self.entries
                .iter_mut()
                .filter(|slot| slot.is_none_or(|held| matches!(held.state, State::Heard { .. })))
                .min_by_key(|slot| slot.map(|held| held.state.worth()))
        };
        if let Some(slot) = slot {
            *slot = Some(Neighbor {
                address,
                state: State::Heard {
                    hardware,
                    until: now.saturating_add(LIFE_NS),
                },
            });
        }
    }

    // Asks for each address at most once a second. Call until it answers `None`.
    pub(crate) fn step(&mut self, now: u64) -> Option<Step> {
        if self.step_at.is_none_or(|at| at > now) {
            return None;
        }
        let mut next: Option<u64> = None;
        for held in self.entries.iter_mut().flatten() {
            let State::Asking {
                act_at, requests, ..
            } = &mut held.state
            else {
                continue;
            };
            if *act_at > now {
                next = Some(next.map_or(*act_at, |next| next.min(*act_at)));
                continue;
            }
            if *requests == REQUESTS {
                held.state = State::Unreachable {
                    until: now.saturating_add(UNREACHABLE_NS),
                };
                return Some(Step::GaveUp);
            }
            *requests += 1;
            *act_at = now.saturating_add(REQUEST_PERIOD_NS);
            return Some(Step::Ask(held.address));
        }
        self.step_at = next;
        None
    }

    fn find(&mut self, address: Ipv4Address) -> Option<&mut Option<Neighbor>> {
        self.entries
            .iter_mut()
            .find(|slot| slot.is_some_and(|held| held.address == address))
    }
}

impl State {
    // The least goes first when a slot is needed.
    const fn worth(self) -> (u8, u64) {
        match self {
            Self::Heard { until, .. } | Self::Unreachable { until } => (0, until),
            Self::Answered { until, .. } => (1, until),
            Self::Asking { act_at, .. } => (2, act_at),
        }
    }
}
