use core::time::Duration;

use anyhow::{Context, Result, ensure};

use super::Draw;

const LONGEST_AFTER_MS: u64 = 1000;
// Three seconds past the patience of a primary, which is the longer one.
const LONGEST_MS: u64 = 6000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Loss {
    PrimaryKilled,
    StandbyKilled,
    LinkCut,
    PrimaryCutOff,
    PrimaryStopped,
    StandbyStopped,
}

impl Loss {
    pub(crate) const ALL: [Self; 6] = [
        Self::PrimaryKilled,
        Self::StandbyKilled,
        Self::LinkCut,
        Self::PrimaryCutOff,
        Self::PrimaryStopped,
        Self::StandbyStopped,
    ];

    pub(crate) const fn name(self) -> &'static str {
        match self {
            Self::PrimaryKilled => "primary-killed",
            Self::StandbyKilled => "standby-killed",
            Self::LinkCut => "link-cut",
            Self::PrimaryCutOff => "primary-cut-off",
            Self::PrimaryStopped => "primary-stopped",
            Self::StandbyStopped => "standby-stopped",
        }
    }

    pub(super) const fn is_final(self) -> bool {
        matches!(self, Self::PrimaryKilled | Self::StandbyKilled)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Point {
    Unfinished,
    Unanswered,
    Idle,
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
pub(super) enum End {
    Never,
    // As the arbiter's answer that grants the next term is carried.
    Granted,
    Answered(Duration),
    After(Duration),
}

impl End {
    fn draw(loss: Loss, is_early: bool, draw: &mut Draw) -> Self {
        if loss.is_final() {
            Self::Never
        } else if is_early {
            Self::After(Duration::from_millis(draw.below(LONGEST_MS)))
        } else if draw.below(2) == 0 {
            Self::Granted
        } else {
            Self::Answered(Duration::from_millis(draw.below(LONGEST_AFTER_MS)))
        }
    }

    pub(super) fn describe(self) -> String {
        match self {
            Self::Never => "for good".to_owned(),
            Self::Granted => "until the next term is granted".to_owned(),
            Self::Answered(time) => format!("until {} ms after the next answer", time.as_millis()),
            Self::After(time) => format!("for {} ms", time.as_millis()),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Planned {
    pub(super) loss: Loss,
    pub(super) point: Point,
    pub(super) end: End,
    pub(super) is_service_shared: bool,
}

pub(super) fn plan(kinds: &[Loss], draw: &mut Draw) -> Vec<Planned> {
    let mut points: Vec<Point> = Point::ALL
        .into_iter()
        .cycle()
        .take((2 * kinds.len()).next_multiple_of(Point::ALL.len()))
        .collect();
    draw.shuffle(&mut points);
    let mut planned = Vec::new();
    for (&loss, points) in kinds.iter().zip(points.chunks(2)) {
        let is_first_early = draw.below(2) == 0;
        for (&point, is_service_shared) in points.iter().zip([true, false]) {
            planned.push(Planned {
                loss,
                point,
                end: End::draw(loss, is_service_shared == is_first_early, draw),
                is_service_shared,
            });
        }
    }
    draw.shuffle(&mut planned);
    planned
}

pub(super) fn one_more_standby(draw: &mut Draw) -> Planned {
    Planned {
        loss: Loss::StandbyKilled,
        point: Point::ALL[draw.below(Point::ALL.len() as u64) as usize],
        end: End::Never,
        is_service_shared: draw.below(2) == 0,
    }
}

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
