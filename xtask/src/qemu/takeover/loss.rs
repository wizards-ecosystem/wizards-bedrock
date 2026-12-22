use core::time::Duration;

use anyhow::{Context, Result, ensure};

use super::Draw;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Loss {
    PrimaryKilled,
    StandbyKilled,
    // Between the machines alone, so either may win the next term.
    LinkCut,
    PrimaryCutOff,
    PrimaryStopped,
}

impl Loss {
    pub(crate) const ALL: [Self; 5] = [
        Self::PrimaryKilled,
        Self::StandbyKilled,
        Self::LinkCut,
        Self::PrimaryCutOff,
        Self::PrimaryStopped,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::PrimaryKilled => "primary-killed",
            Self::StandbyKilled => "standby-killed",
            Self::LinkCut => "link-cut",
            Self::PrimaryCutOff => "primary-cut-off",
            Self::PrimaryStopped => "primary-stopped",
        }
    }

    pub(super) const fn is_final(self) -> bool {
        matches!(self, Self::PrimaryKilled | Self::StandbyKilled)
    }
}

// Where in the exchange with the client a loss falls.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Point {
    // A part of a request has reached the primary.
    Unfinished,
    // A whole request has, and no answer has left.
    Unanswered,
    Idle,
    // The standby has some of a later snapshot and not all.
    Transfer,
}

impl Point {
    pub(super) const ALL: [Self; 4] = [
        Self::Unfinished,
        Self::Unanswered,
        Self::Idle,
        Self::Transfer,
    ];

    pub(super) const fn describe(self) -> &'static str {
        match self {
            Self::Unfinished => "before a request was whole",
            Self::Unanswered => "between a request and its answer",
            Self::Idle => "between two requests",
            Self::Transfer => "during the transfer of a later snapshot",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Planned {
    pub(super) loss: Loss,
    pub(super) point: Point,
    // From this loss on frames for the service go to every machine, or else only where a switch
    // would send them.
    pub(super) is_service_shared: bool,
}

// Each kind twice, once with either way to carry the service's frames.
pub(super) fn plan(kinds: &[Loss], draw: &mut Draw) -> Vec<Planned> {
    let mut points: Vec<Point> = Point::ALL
        .into_iter()
        .cycle()
        .take((2 * kinds.len()).next_multiple_of(Point::ALL.len()))
        .collect();
    draw.shuffle(&mut points);
    let mut planned: Vec<Planned> = kinds
        .iter()
        .flat_map(|&loss| [(loss, true), (loss, false)])
        .zip(points)
        .map(|((loss, is_service_shared), point)| Planned {
            loss,
            point,
            is_service_shared,
        })
        .collect();
    draw.shuffle(&mut planned);
    planned
}

// What the losses of one check were and what each cost the client.
#[derive(Default)]
pub(super) struct Toll(Vec<(Planned, Duration)>);

impl Toll {
    pub(super) const fn count(&self) -> usize {
        self.0.len()
    }

    pub(super) fn add(&mut self, planned: Planned, silence: Duration) {
        self.0.push((planned, silence));
    }

    pub(super) fn count_of(&self, loss: Loss) -> usize {
        self.0.iter().filter(|(it, _)| it.loss == loss).count()
    }

    pub(super) fn conclude(&self, kinds: &[Loss]) -> Result<()> {
        for &loss in kinds {
            ensure!(
                self.count_of(loss) >= 2,
                "the loss {} fell {} times",
                loss.name(),
                self.count_of(loss)
            );
            let silences: Vec<String> = self
                .0
                .iter()
                .filter(|(it, _)| it.loss == loss)
                .map(|(it, silence)| format!("{} ms {}", silence.as_millis(), it.point.describe()))
                .collect();
            println!(
                "[xtask] takeover: {} left the client without an answer for {}",
                loss.name(),
                silences.join(", ")
            );
        }
        if kinds.len() == Loss::ALL.len() {
            for point in Point::ALL {
                self.0
                    .iter()
                    .find(|(it, _)| it.point == point)
                    .with_context(|| format!("no loss fell {}", point.describe()))?;
            }
        }
        Ok(())
    }
}
