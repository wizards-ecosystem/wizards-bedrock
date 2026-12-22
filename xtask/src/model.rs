use std::fs::{self, File};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};

use crate::paths::{Paths, reserve_directory};

const MODELS: &str = "models";
const CLEAN: &str = "Model checking completed. No error has been found.";

// Each configuration with the invariant TLC must report violated, or none for a correct model.
const RUNS: &[(&str, &str, Option<&str>)] = &[
    (
        "Rehome.tla",
        "Rehome.frozen-commit.cfg",
        Some("Conservation"),
    ),
    ("Rehome.tla", "Rehome.write-once.cfg", Some("NoFalseClose")),
    ("DmaLoan.tla", "DmaLoan.cfg", None),
    (
        "DmaLoan.tla",
        "DmaLoan.unchecked-target.cfg",
        Some("Exclusive"),
    ),
    ("DmaLoan.tla", "DmaLoan.live-mapper.cfg", Some("Exclusive")),
    (
        "DmaLoan.tla",
        "DmaLoan.early-release.cfg",
        Some("Exclusive"),
    ),
    ("DmaLoan.tla", "DmaLoan.undrained.cfg", Some("Quarantine")),
    ("DurableReceipt.tla", "DurableReceipt.cfg", None),
    (
        "DurableReceipt.tla",
        "DurableReceipt.no-data-flush.cfg",
        Some("ReceiptHasOutcome"),
    ),
    (
        "DurableReceipt.tla",
        "DurableReceipt.unchecked-identity.cfg",
        Some("ReadyHasOutcome"),
    ),
    ("Ring.tla", "Ring.cfg", None),
    ("RingMemory.tla", "RingMemory.cfg", None),
    (
        "RingMemory.tla",
        "RingMemory.store-relaxed.cfg",
        Some("NoStalePayload"),
    ),
    (
        "RingMemory.tla",
        "RingMemory.load-relaxed.cfg",
        Some("NoStalePayload"),
    ),
    (
        "RingMemory.tla",
        "RingMemory.no-reservation.cfg",
        Some("ReservationsAreLive"),
    ),
    (
        "RingMemory.tla",
        "RingMemory.duplicate-terminal.cfg",
        Some("OneCompletionPerOperation"),
    ),
    ("FileTurns.tla", "FileTurns.cfg", None),
    (
        "FileTurns.tla",
        "FileTurns.stale-slot.cfg",
        Some("RunningOwnsRequest"),
    ),
    (
        "FileTurns.tla",
        "FileTurns.owner-charge.cfg",
        Some("ChargedToSubmitter"),
    ),
    (
        "FileTurns.tla",
        "FileTurns.stale-payer.cfg",
        Some("SelectedPayer"),
    ),
    ("Wakeup.tla", "Wakeup.cfg", None),
    (
        "Wakeup.tla",
        "Wakeup.untagged-claim.cfg",
        Some("OneCompletion"),
    ),
    ("Shootdown.tla", "Shootdown.cfg", None),
    (
        "Shootdown.tla",
        "Shootdown.stale-slot.cfg",
        Some("FreedOnlyWhenFlushed"),
    ),
    ("IdleRoot.tla", "IdleRoot.cfg", None),
    (
        "IdleRoot.tla",
        "IdleRoot.no-return.cfg",
        Some("FreedOnlyWhenUnloaded"),
    ),
    (
        "IdleRoot.tla",
        "IdleRoot.unpublished.cfg",
        Some("FreedOnlyWhenUnloaded"),
    ),
    (
        "IdleRoot.tla",
        "IdleRoot.early-unpublish.cfg",
        Some("FreedOnlyWhenUnloaded"),
    ),
    ("PcidShootdown.tla", "PcidShootdown.cfg", None),
    (
        "PcidShootdown.tla",
        "PcidShootdown.active-only.cfg",
        Some("FreedOnlyWhenInvalidated"),
    ),
    ("Pin.tla", "Pin.cfg", None),
    ("Pin.tla", "Pin.no-reload.cfg", Some("NoReuseWhilePinned")),
    ("PinPerCpu.tla", "PinPerCpu.cfg", None),
    (
        "PinPerCpu.tla",
        "PinPerCpu.no-state-check.cfg",
        Some("NoLatePins"),
    ),
    (
        "PinPerCpu.tla",
        "PinPerCpu.no-generation-check.cfg",
        Some("NoReuseWhilePinned"),
    ),
    ("PinQuiescence.tla", "PinQuiescence.cfg", None),
    (
        "PinQuiescence.tla",
        "PinQuiescence.skip-wait.cfg",
        Some("NoReuseWhilePinned"),
    ),
    (
        "PinPerCpu.tla",
        "PinPerCpu.skip-slot.cfg",
        Some("NoReuseWhilePinned"),
    ),
    ("Call.tla", "Call.cfg", None),
    ("Call.tla", "Call.unchecked-reply.cfg", Some("ReplyOnce")),
    ("ProcessExit.tla", "ProcessExit.cfg", None),
    (
        "ProcessExit.tla",
        "ProcessExit.early-count.cfg",
        Some("BudgetReturned"),
    ),
    (
        "ProcessExit.tla",
        "ProcessExit.borrowed.cfg",
        Some("NoBorrowedReuse"),
    ),
    (
        "ProcessExit.tla",
        "ProcessExit.ignore-kill.cfg",
        Some("FirstEnding"),
    ),
    ("ProcessEvent.tla", "ProcessEvent.cfg", None),
    (
        "ProcessEvent.tla",
        "ProcessEvent.no-recheck.cfg",
        Some("NoLostSignal"),
    ),
    ("ParkRing.tla", "ParkRing.cfg", None),
    (
        "ParkRing.tla",
        "ParkRing.late-eligibility.cfg",
        Some("FrozenDrained"),
    ),
    ("Freeze.tla", "Freeze.cfg", None),
    ("Freeze.tla", "Freeze.partial.cfg", Some("StableCut")),
    ("Freeze.tla", "Freeze.active-spawn.cfg", Some("StableCut")),
    ("Freeze.tla", "Freeze.busy-ring.cfg", Some("StableCut")),
    ("Freeze.tla", "Freeze.no-recheck.cfg", Some("NoLostWake")),
    ("Freeze.tla", "Freeze.missed-stop.cfg", Some("NoLostWake")),
    ("Freeze.tla", "Freeze.stale-wake.cfg", Some("ExactArrivals")),
    (
        "Freeze.tla",
        "Freeze.resume-capture.cfg",
        Some("StableCapture"),
    ),
    (
        "Freeze.tla",
        "Freeze.unpark-capture.cfg",
        Some("StableCapture"),
    ),
    ("Freeze.tla", "Freeze.failed-guard.cfg", Some("GuardOwned")),
    ("MappingGate.tla", "MappingGate.cfg", None),
    (
        "MappingGate.tla",
        "MappingGate.ignore-pending.cfg",
        Some("WriterPriority"),
    ),
    (
        "MappingGate.tla",
        "MappingGate.leaked-writer.cfg",
        Some("WaitingMatchesPending"),
    ),
    (
        "MappingGate.tla",
        "MappingGate.early-snapshot.cfg",
        Some("SnapshotExclusive"),
    ),
    ("Clone.tla", "Clone.cfg", None),
    ("Clone.tla", "Clone.stale-acquire.cfg", Some("ReadLifetime")),
    (
        "Clone.tla",
        "Clone.uncounted-read.cfg",
        Some("ReadLifetime"),
    ),
    (
        "Clone.tla",
        "Clone.early-release.cfg",
        Some("BackingLifetime"),
    ),
    ("Clone.tla", "Clone.partial.cfg", Some("CompleteRestore")),
    ("Clone.tla", "Clone.failed-entry.cfg", Some("EntryBarrier")),
    (
        "Clone.tla",
        "Clone.early-dispatch.cfg",
        Some("DispatchBarrier"),
    ),
    (
        "Clone.tla",
        "Clone.double-dispatch.cfg",
        Some("ConsumedOnce"),
    ),
    ("Clone.tla", "Clone.lost-retire.cfg", Some("ConsumedOnce")),
    ("Clone.tla", "Clone.early-move.cfg", Some("Reconnect")),
    ("Clone.tla", "Clone.unchecked-move.cfg", Some("Reconnect")),
    (
        "Clone.tla",
        "Clone.run-after-kill.cfg",
        Some("EntryBarrier"),
    ),
    ("Inherited.tla", "Inherited.cfg", None),
    (
        "Inherited.tla",
        "Inherited.alias-release.cfg",
        Some("SourceLifetime"),
    ),
    (
        "Inherited.tla",
        "Inherited.alias-debit.cfg",
        Some("Charges"),
    ),
    (
        "Inherited.tla",
        "Inherited.failed-credit.cfg",
        Some("Charges"),
    ),
    (
        "Inherited.tla",
        "Inherited.before-flush.cfg",
        Some("FlushBarrier"),
    ),
    (
        "Inherited.tla",
        "Inherited.early-drain.cfg",
        Some("SourceLifetime"),
    ),
    ("SealBatch.tla", "SealBatch.cfg", None),
    (
        "SealBatch.tla",
        "SealBatch.short-local.cfg",
        Some("ReadOnly"),
    ),
    (
        "SealBatch.tla",
        "SealBatch.missed-cpu.cfg",
        Some("ReadOnly"),
    ),
    (
        "SealBatch.tla",
        "SealBatch.issue-first.cfg",
        Some("ReadOnly"),
    ),
    (
        "SealBatch.tla",
        "SealBatch.newest-ack.cfg",
        Some("ReadOnly"),
    ),
    (
        "SealBatch.tla",
        "SealBatch.oldest-wait.cfg",
        Some("ReadOnly"),
    ),
    ("ServiceLoan.tla", "ServiceLoan.cfg", None),
    (
        "ServiceLoan.tla",
        "ServiceLoan.unchecked-ancestor.cfg",
        Some("NoInvalidBilling"),
    ),
    ("Rehome.tla", "Rehome.third.cfg", None),
    // Run the largest temporal graph last so its resource demands cannot hide other results.
    ("Rehome.tla", "Rehome.small.cfg", None),
];

// Every `of`th configuration from `first`, so machines can share the work.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Part {
    first: usize,
    of: usize,
}

impl Default for Part {
    fn default() -> Self {
        Self { first: 0, of: 1 }
    }
}

impl Part {
    pub(crate) fn parse(text: &str) -> Result<Self> {
        text.split_once('/')
            .and_then(|(at, of)| Some((at.parse::<usize>().ok()?, of.parse::<usize>().ok()?)))
            .filter(|(at, of)| (1..=*of).contains(at) && *of <= RUNS.len())
            .map(|(at, of)| Self { first: at - 1, of })
            .with_context(|| format!("`{text}` is not a part such as 2/8"))
    }
}

pub(crate) fn verify(paths: &Paths, part: Part) -> Result<()> {
    crate::vendor::verify_listing(&paths.tla_checksums())?;
    let run = reserve_directory(&paths.target_dir().join("model-check"))?;
    println!(
        "[xtask] model-check: logs and checkpoints in {}",
        run.display()
    );
    let mut failures = Vec::new();
    for &(model, config, violated) in RUNS.iter().skip(part.first).step_by(part.of) {
        println!("[xtask] model-check: TLC over {MODELS}/{model} with {config}");
        let scratch = run.join(config);
        fs::create_dir(&scratch).with_context(|| format!("creating {}", scratch.display()))?;
        let transcript = run.join(format!("{config}.log"));
        let log = File::create(&transcript)
            .with_context(|| format!("creating {}", transcript.display()))?;
        let diagnostics = log.try_clone()?;
        let status = Command::new("java")
            .current_dir(paths.root().join(MODELS))
            // TLC's default collector spends most of a short run in garbage collection.
            .arg("-XX:+UseParallelGC")
            .arg("-cp")
            .arg(paths.tla_jar())
            .args([
                "tlc2.TLC", "-cleanup", "-noGenerateSpecTE", "-lncheck", "final", "-metadir",
            ])
            .arg(&scratch)
            .args(["-config", config, model])
            .stdout(Stdio::from(log))
            .stderr(Stdio::from(diagnostics))
            .status()
            .context("could not run java; put the JVM that runs TLC on PATH")?;
        let bytes =
            fs::read(&transcript).with_context(|| format!("reading {}", transcript.display()))?;
        let report = String::from_utf8_lossy(&bytes);
        for line in report.lines() {
            let states = line.contains("distinct states found") && !line.starts_with("Progress");
            if states || line.starts_with("Finished in") {
                println!("[xtask] model-check: {line}");
            }
        }
        let expected = match violated {
            None => status.success() && report.contains(CLEAN),
            Some(invariant) => {
                !status.success()
                    && report.contains(&format!("Error: Invariant {invariant} is violated."))
            }
        };
        if !expected {
            print!("{report}");
            eprintln!("[xtask] unexpected TLC result for {config} ({status})");
            failures.push(config);
        }
    }
    ensure!(
        failures.is_empty(),
        "TLC did not classify these configurations as expected: {}",
        failures.join(", ")
    );
    println!("[xtask] model-check classified every configuration it ran");
    Ok(())
}
