use core::time::Duration;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Error, Result, anyhow, bail, ensure};
use boot_record::{Exit, Record};
use native_abi::witness::durable;
use native_abi::witness::takeover::{Report, Standby};

use crate::paths::{Paths, RunDirectory};
use crate::qemu::{
    BlockFixture, Control, Event, Installation, Machine, Processors, Remapping, serial,
};

const POLL: Duration = Duration::from_millis(5);
const LAST_WORDS: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Digest {
    Given(u64),
    Taken(u64),
}

impl Digest {
    const fn value(self) -> u64 {
        match self {
            Self::Given(digest) | Self::Taken(digest) => digest,
        }
    }
}

pub(super) struct Guest {
    pub(super) number: usize,
    // Before the directory, so that QEMU has let go of its files.
    machine: Machine,
    _run: RunDirectory,
    term: Option<u64>,
    follows: Option<(u64, Standby)>,
    digests: Vec<Digest>,
    pub(super) takeovers: Vec<(u64, usize)>,
    is_doomed: bool,
    is_gone: bool,
    pub(super) served: Vec<u64>,
    has_replayed: bool,
    // Also in `digests`.
    pub(super) reached: Vec<u64>,
}

impl Guest {
    pub(super) fn launch(
        paths: &Paths,
        image: &Path,
        installation: &Installation,
        backend: &str,
        number: usize,
    ) -> Result<Self> {
        let run = RunDirectory::create(paths)?;
        std::fs::copy(image, run.image()).context("copying the image for one machine")?;
        let command = installation.command_with_network(
            &run,
            Remapping::Present,
            Processors::Two,
            BlockFixture::ReadOnly,
            backend,
        )?;
        println!("[xtask] takeover: starting machine {number}");
        Ok(Self {
            number,
            machine: Machine::launch_named(command, Control::Qmp, &format!("{number}| "))?,
            _run: run,
            term: None,
            follows: None,
            digests: Vec::new(),
            takeovers: Vec::new(),
            is_doomed: false,
            is_gone: false,
            served: Vec::new(),
            has_replayed: false,
            reached: Vec::new(),
        })
    }

    pub(super) const fn term(&self) -> Option<u64> {
        self.term
    }

    pub(super) fn follows(&self, term: u64) -> Option<Standby> {
        self.follows
            .filter(|(followed, _)| *followed == term)
            .map(|(_, standby)| standby)
    }

    pub(super) fn process(&self) -> u32 {
        self.machine.child.id()
    }

    pub(super) const fn is_doomed(&self) -> bool {
        self.is_doomed
    }

    pub(super) const fn doom(&mut self) {
        self.is_doomed = true;
    }

    pub(super) const fn is_gone(&self) -> bool {
        self.is_gone
    }

    pub(super) fn is_past(&self, term: u64) -> bool {
        self.term.is_none_or(|held| held >= term)
            && self.follows.is_none_or(|(followed, _)| followed >= term)
    }

    pub(super) fn last_digest(&self) -> Option<u64> {
        self.digests
            .last()
            .filter(|_| !self.served.is_empty())
            .map(|digest| digest.value())
    }

    pub(super) fn has(&self, digest: u64) -> bool {
        self.digests.iter().any(|it| it.value() == digest)
    }

    // `lost` can have been killed before it said so only if it said nothing after what both share.
    pub(super) fn unconfirmed(&self, count: usize, lost: &Self) -> Option<u64> {
        let (newest, earlier) = self.digests[..count].split_last()?;
        let shared = earlier.iter().rev().find(|it| lost.has(it.value()))?;
        let last = lost.digests.last()?;
        (last.value() == shared.value()).then(|| newest.value())
    }

    pub(super) const fn has_ended(&self) -> bool {
        self.has_replayed && !self.served.is_empty()
    }

    pub(super) fn given(&self) -> impl Iterator<Item = u64> {
        self.digests.iter().filter_map(|digest| match digest {
            Digest::Given(digest) => Some(*digest),
            Digest::Taken(_) => None,
        })
    }

    pub(super) fn taken(&self) -> impl Iterator<Item = u64> {
        self.digests.iter().filter_map(|digest| match digest {
            Digest::Taken(digest) => Some(*digest),
            Digest::Given(_) => None,
        })
    }

    pub(super) fn report_hang(&mut self) {
        if self.is_gone {
            return;
        }
        println!("[xtask] takeover: machine {}:", self.number);
        self.machine.report_hang();
    }

    pub(super) fn next(&mut self) -> Result<Option<Report>> {
        let number = self.number;
        if self.is_gone {
            return Ok(None);
        }
        loop {
            let line = match self.machine.next(Instant::now() + POLL)? {
                Event::Line(line) => line,
                Event::Exited(_) if self.is_doomed => {
                    self.is_gone = true;
                    return Ok(None);
                }
                Event::Exited(status) => bail!("QEMU of machine {number} exited ({status})"),
                Event::TimedOut => return Ok(None),
            };
            serial::require_no_panic(&line, "takeover")
                .with_context(|| format!("watching machine {number}"))?;
            ensure!(!line.contains("iommu: fault"), "machine {number}: {line}");
            match serial::read_record(&line)? {
                Some(Record::Exit(Exit { status })) => {
                    if let Some(report) = Report::decode(status) {
                        return Ok(Some(report));
                    }
                    match durable::Report::decode(status) {
                        Some(durable::Report::Served(state)) => self.served.push(state),
                        _ => return Err(self.failure(status)),
                    }
                }
                Some(Record::Fault(fault)) => {
                    bail!("a program of machine {number} faulted: {fault:x?}")
                }
                _ => {}
            }
        }
    }

    // The kernel names a program's fault after it has told the program's parent.
    fn failure(&mut self, status: u64) -> Error {
        let deadline = Instant::now() + LAST_WORDS;
        while let Ok(Event::Line(line)) = self.machine.next(deadline) {
            if let Ok(Some(Record::Fault(fault))) = serial::read_record(&line) {
                return anyhow!("a program of machine {} faulted: {fault:x?}", self.number);
            }
        }
        anyhow!(
            "a program of machine {} ended with {status:#x}",
            self.number
        )
    }

    // `granted` is the newest term that the arbiter's own answers gave this machine.
    pub(super) fn take(&mut self, report: Report, granted: Option<u64>) -> Result<()> {
        let number = self.number;
        println!("[xtask] takeover: machine {number} reports {report:x?}");
        match report {
            Report::Granted(term) => {
                ensure!(
                    granted == Some(term),
                    "machine {number} claims term {term}, and the arbiter gave it {granted:?}"
                );
                if let Some((followed, _)) = self.follows {
                    self.takeovers.push((followed, self.digests.len()));
                }
                self.term = Some(term);
                self.follows = None;
            }
            Report::Refused(_) => {
                self.term = None;
                self.follows = None;
            }
            Report::Paired(term) => ensure!(
                self.term == Some(term),
                "machine {number} paired in term {term}, which it does not hold"
            ),
            Report::Following(term, standby) => {
                ensure!(
                    self.term.is_none(),
                    "machine {number} holds {:?} and follows in term {term}",
                    self.term
                );
                ensure!(
                    self.follows.is_none(),
                    "machine {number} follows in term {term} and never gave up the copy of {:?}",
                    self.follows
                );
                self.follows = Some((term, standby));
            }
            Report::Digest(digest) => self.digests.push(match self.term {
                Some(_) => Digest::Given(digest),
                None => Digest::Taken(digest),
            }),
            Report::Reached(digest) => {
                ensure!(
                    self.term.is_none(),
                    "machine {number} holds {:?} and reports the replay of a standby",
                    self.term
                );
                self.digests.push(Digest::Taken(digest));
                self.reached.push(digest);
            }
            Report::Replayed(digest) => {
                ensure!(
                    self.digests.last() == Some(&Digest::Given(digest)),
                    "the replay of machine {number} ended with the digest {digest:012x}, not with \
                     its last checkpoint's"
                );
                self.has_replayed = true;
            }
            Report::DigestDiffers | Report::Strayed(_) | Report::Broken(_) => {
                bail!("machine {number} found a claim broken: {report:x?}")
            }
        }
        Ok(())
    }
}
