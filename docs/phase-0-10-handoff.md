# Bedrock Phase 0–10 handoff

Updated December 12, 2026, 17:42 MST. Qualification is open. The remaining work is the Intel 82574L throughput gate, two wider Rehome runs, and both VMware Workstation boots with the shipped terminal check. The owner cleared the previous goal. The laptop processes below were already running at the handoff snapshot.

## Source and scope

- The source under qualification is `8d9c7f07ca85fc8a4934d9861d863d8a78cef099`. GitHub `main` and the clean laptop checkout at `~/wzk/bedrock/repo` pointed there at handoff. This handoff is a documentation-only change on top of that source.
- The takeover fast-forwarded `af115950` to the owner's `a7ff192ae572221aa1bdf9a3b10e3e67de3d4a00`, bringing in 50 commits. Historical work was reconciled before 32 additional checkpoints landed on `main`. The original Windows copy of `Bedrock-a7ff192a-Handoff.md` is still untracked and intact. Its SHA-256 is `50893d793295605d425a47f4cbbcaf667a2b13d368aa7de9859fd2efe0a31066`.
- Start with [AGENTS.md](../AGENTS.md), the [roadmap](roadmap.md), [decisions](decisions.md), and [statements](statements.md). The owner authorized the laptop checks for this takeover and deferred desktop Workstation use. Use the established SSH connection to The-Wizards-Wand. Builds and test tiers run on the laptop. Leave `RUSTFLAGS` unset. The pinned laptop toolchain is under `~/wzk/ci-home/rustup`, and `~/wzk/bedrock/qemu-wrap/bin` contains the QEMU wrapper used for the gate.
- Phase 11 whole-world snapshot and clone, weighted service across simultaneously active CPUs for independent owners, and general writable disk grants remain in their roadmap scope. Uncertain DMA teardown retains its loan and refuses readmission. The Intel 82574L witness exercises one hardware pair across four CPU placements. VirtIO is the concurrent four-pair TAP witness.

## Changes on main

- Phases 0–6. The boot and storage gates exercise protected CPU entry, timer and fault paths, native execution, positive NVMe and read-only FAT32, and degraded refusal paths. PIT calibration and watchdog samples reject terminal and wrapped counts. FAT enumeration refuses an `OpenAt` result that would duplicate the starting directory.
- Phase 7. Spawn reserves thread quota, arena frames, and a guarded stack slot before construction. Refusal restores the staged handles and placement cursor. Exit refunds thread credit after retirement. The root supervisor witnesses lifecycle and rehomes both channel ends. A descendant loader can stage a sealed initializer with a prepaid private page, copy it on first write, and hold its backing by generation until the required shootdowns and ancestor teardown barrier complete. Replay receipts have a versioned record format.
- Phase 8. The SMP witness reports service for sibling worlds on two and four CPUs, including still-open service intervals. Paired-root shootdowns and scheduling concurrency have model coverage. TCG did not expose PCID in the four-CPU run.
- Phase 9. DMA queue bookkeeping is charged to the owner arena, optional NVMe queue backing is reserved at controller selection, and the recovery witness verifies receipts after abrupt machine loss. TAP lanes are brought up before binding peers. VirtIO verifies replies by batch identity and rechecks completions before waiting. An opt-in Intel image records publication, interrupt, wake, and dispatch intervals.
- Phase 10. The image store authenticates metadata before granting read access. The witness covers delegated digest reads, deduplication, sparse reads, reassignment, reopening, and corrupt or malformed media refusal. FAT32 stays read-only.

## Verified qualification

| Gate | Result for the source under qualification |
| --- | --- |
| `cargo xtask ci` | Passed. 71 host tests and 46/46 checks in each release and debug boot. The shipped and degraded boots, crash receipt recovery, and store round trips at 512 B and 4 KiB passed. |
| `cargo xtask test-boot --release --four-cpus` | 46/46. Four CPUs ran work. PCID was unavailable in TCG. |
| `cargo xtask verify` | All 12 declared roots passed on the pinned toolchain. |
| Standard `cargo xtask model-check` | All 42 configurations matched, with 16 clean runs and 26 deliberate faults. `Rehome.small.cfg` reached 5,991,621 generated states, 1,008,070 distinct, zero queued, and depth 33. It passed the liveness checks. |
| `cargo xtask recovery-check` | Passed. Six kill-to-durable-acknowledgment measurements were 40, 39, 32, 48, 28, and 32 ms. The reopened disk verified through batch 2,788 after abrupt VM loss. The gate requires each sample below 50 ms. |
| `block-bench`, `nvme-bench`, `net-check`, `net-bench` | Passed. Fenced medians were 91.42% for VirtIO block, 92.95% and 91.31% for NVMe 512 B and 4 KiB, and 95.27% for four-pair TAP. The functional VirtIO network check passed across two generations. |
| `cargo xtask e1000e-check` | Failed throughput. The main run measured 87.8% and two repeats measured 86.6% and 87.4%. All verified 133,120 frames each direction, four fenced generations, and one driver kill. The accepted median range is 90–110% inclusive at batch 32. |
| Shipped QEMU framebuffer | The archived capture for this revision shows the boot banner, `help`, and `ls` listing `HELLO.TXT`, `BIG.BIN`, and `DATA/`. |
| Workstation | Both machines were generated and hashed. Their Workstation boots and qualification are pending. |

The standard TLC command ran from clean `9d38b89a9fda09e2ee00f8db640e835530b97adf`. Its `models` tree `a8d17dcfd5b7f0f80dc99d539993caf00c7f55a4`, `tools/tla` tree `82515bb418753360eaf34aafc0501fb48c34a516`, and `xtask/src/model.rs` blob `2a78e6525fa26bbff3e1070794e1eadd294785e6` match the source under qualification byte for byte.

## Resume on the laptop

The paths below are relative to `~/wzk/bedrock`. The PIDs and counts are observations at handoff. Recheck each process and its working directory before acting. If a process is absent, inspect its log, `exit.code`, checksums, and checkpoints before deciding whether it needs recovery.

| Job | Path and live state at handoff |
| --- | --- |
| Exact `Rehome.cfg` | `rehome-default-8d9c7f07.TqJsUo/`, PID `2749555`, one worker. `tlc.log` showed 1,450,532 distinct states, 633,667 queued, depth 15. |
| Wider `Rehome.bounce.cfg` | `rehome-bounce-2bb946d8.dhYSZA/`, PID `2722290`, two workers. `tlc.log` showed 205,239,547 distinct states, 59,697,190 queued, depth 28. |
| Matched Intel comparison | `phase-9-e1000e-pipeline.6uBK9x/`, PID `2878609`. `matched-watch.log` showed no qualifying quiet window or completed sample. |

```bash
cd ~/wzk/bedrock
ps -o pid,stat,etime,time -p 2722290,2749555,2878609
for pid in 2722290 2749555 2878609; do readlink "/proc/$pid/cwd"; done
tail -n 12 rehome-default-8d9c7f07.TqJsUo/tlc.log
tail -n 12 rehome-bounce-2bb946d8.dhYSZA/tlc.log
tail -n 12 phase-9-e1000e-pipeline.6uBK9x/matched-watch.log
```

The two wider TLC runs checkpoint every ten minutes. Both were still exploring states. The bounce run executes `2bb946d88877c551b95b4c84a69a3e3637b2fd5a`. Its config and predicates match current source. A source review found that the intervening normalization discards unobservable retired placement, link history, and completed scratch state. Record any eventual verdict against the actual tested revision. The changed fingerprints prevent checkpoint reuse across revisions. Preserve both wider results. The three directed controls in `rehome-directed-8d9c7f07.RtR0SA/` reached `Bound` for `no-recheck`, `Link` for `tip-teardown`, and `WriteBound` for `write-uncapped`.

### Intel 82574L

- The queued comparison runs clean main and the two-burst pipeline in order `A/G/G/A`. It waits for three samples at or below 1.20 external logical CPUs, checks CPU pressure, and pauses its own TLC jobs during the measured window. The launcher verifies their directories before signalling and resumes them after the run. Keep each `matched-*.log`, `matched-*.exit`, and `matched-*-pressure.log`. The launcher exit records orchestration. Each sample's log and exit determine whether the gate passed.
- The benchmarked prototype is `phase-9-e1000e-pipeline.6uBK9x/pipeline-built.patch`, SHA-256 `8c2ee67e10190dc8e283071f26cd24ef4652f29b5b9670b5f939bcb120185d32`. It overlaps two batches of 32 on one pair, uses 72 descriptors and 74 pages, records the prior batch checked for completion, and preserves frame identity, CPU and generation authorization, and kill/reconnect with an armed receive. Functional smoke verified all frames at 78.7% under contention. The later timing smoke verified all frames at 82.1% under contention. Both medians missed the gate.
- The latest full candidate, including timing for both outstanding bursts and the DMA whole-page pairing guard, is `phase-0-10-user-return.2rKm44/pipeline-dma-guard.patch`, SHA-256 `912417bfae2e4ba9bb7d06bc30eeb57282adeaf975879789e880bdde96841f57`. It applies to `8d9c7f07`. `pipeline-dma-guard-check.log` records a passing `cargo kcheck --locked --offline --features wizard-kernel/e1000e-timings`. The final guard revision still needs runtime measurement. The matching detached Windows worktree is under `%TEMP%/bedrock-e1000e-pipeline-0a162e192cd0412d9925ab6844426257`.
- Earlier tests of aligned copies and a cheaper clock read returned 89.7% and 94.3% next to baseline samples of 72.7% and 82.7%. The return-path and inline experiments were inconclusive, and Thin LTO failed on incompatible LLVM code models. The diagnostics archive contains these samples and instrumented timings. An earlier 90.3% Intel pass belonged to `2bb946d8`.
- Review the quiet comparison first. Check repeatability, all four placements and frame totals, and absolute fenced throughput. If the pipeline earns a landing, test the final candidate and qualify the resulting code revision. Keep the existing throughput band and recovery bound. If the comparison misses, use the timing diagnostics to find where fenced time is spent before deciding on the next change.

### VMware Workstation

The generated pair is in `phase-0-10-qualification-97e9ff4d.41B0C1/source/vm/` on the laptop. Verified Windows copies are under `%TEMP%/bedrock-8d9c7f07-vmware-37648665/machines/vm/`. The VMX, boot image, scratch NVMe disk, ACPI table, and identity-tagged empty transcript were preserved for each machine. Use the Workstation window the owner authorizes.

1. If the source changes, generate and archive a fresh pair for the new revision. Use a disposable copy of each verified machine for its cold boot.
2. Cold-boot `self-test/bedrock.vmx`. Capture one complete boot verdict, four online and working CPUs, VT-d translation, first NVMe candidate retirement, NVMe online, and FAT32 mount. Record PCID on the Workstation guest.
3. Separately cold-boot `shipped/bedrock.vmx`. Wait for settled and the witness, supervisor, and loader exit records. In the Workstation guest, run `help` and `ls` and capture the rendered output. Power both VMs off and preserve the original serial transcripts and evidence. Save a failed machine and transcript before another attempt.
4. Put each captured `serial-*.log` beside its matching original VMX and disk in the exact laptop checkout. Preserve the boot-side originals and compare the image hashes. From that checkout run `cargo xtask qualify-vmware` and `cargo xtask qualify-vmware --shipped`. Both must exit zero. The validators check image identity, a fresh rebuild's disk hash, required serial records, and absence of panics. The Workstation console evidence covers the terminal check.

## Evidence archives

Each path is relative to `~/wzk/bedrock` on the laptop. The five archives are also under `%TEMP%/bedrock-8d9c7f07-vmware-37648665` on Windows. Check the archive hash before restoring or relying on any of its contents.

| Archive | Laptop directory | SHA-256 |
| --- | --- | --- |
| `Bedrock-8d9c7f07-build-and-ci-evidence.tar.gz` | `phase-0-10-qualification-97e9ff4d.41B0C1` | `a20ff582d35717bef3c6083504f1f7a98f4dd6fd7219631afb5b4780726f61aa` |
| `Bedrock-8d9c7f07-driver-baseline.tar.gz` | `phase-0-10-qualification-97e9ff4d.41B0C1` | `617e66c99e98a476f0c41dcd7d39b4349ac440357aa32c869df3cbee5c3fcb2f` |
| `Bedrock-8d9c7f07-Intel-Diagnostics.tar.gz` | `e1000e-scalar-copy.j9FkYO` | `6d1548c00b67b462f4900c5dfc741f4bd606465829957daf886470c5d1848fdb` |
| `Bedrock-8d9c7f07-VMware.tar.gz` | `phase-0-10-qualification-97e9ff4d.41B0C1` | `5c23207695d40f8cb157e64b4c12410b13b2a8047c701e7d5d99b21528aa5737` |
| `Bedrock-9d38b89a-Standard-Model-Evidence.tar.gz` | `rehome-standard-9d38b89a.Htjqmt` | `a0003ae93f86056a9e33da2adb3f5c6b2f173884f0ce4bbc7a3799575b1ad013` |

The CI archive includes the exact framebuffer capture `help-and-ls.png`, SHA-256 `6b7cbe39600fefcf442e0988a884c77b281d5ecf4d55ef95a0e1bd56e26d33e0`. Keep the native VMware serial files, performance samples, and TLC manifests with the evidence when the remaining gates finish.

Close the handoff after the final code is on `main`, the Intel gate passes, both wider model runs have clean verdicts, and both Workstation boots and the interactive check are recorded. Recheck the owner’s exact-commit CI and VMware requirements before any release. Phase 11 and release publication are separate work.
