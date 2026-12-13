# Bedrock Phase 0–10 handoff

Updated December 12, 2026, 18:35 MST. Qualification is open. The remaining work is the Intel 82574L throughput gate, two wider Rehome runs, and both VMware Workstation boots with the shipped terminal check. A second takeover that evening reviewed the 32 checkpoints independently, read the archived Intel samples, and replaced the queued Intel comparison. The laptop processes below were running at 18:31.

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
| `cargo xtask e1000e-check` | Failed throughput. The main run measured 87.8% and two repeats measured 86.6% and 87.4%. Ten samples on a quiet host measured 72.7–87.1%. All verified 133,120 frames each direction, four fenced generations, and one driver kill. The accepted median range is 90–110% inclusive at batch 32. |
| Shipped QEMU framebuffer | The archived capture for this revision shows the boot banner, `help`, and `ls` listing `HELLO.TXT`, `BIG.BIN`, and `DATA/`. |
| Workstation | Both machines were generated and hashed. Their Workstation boots and qualification are pending. |

The standard TLC command ran from clean `9d38b89a9fda09e2ee00f8db640e835530b97adf`. Its `models` tree `a8d17dcfd5b7f0f80dc99d539993caf00c7f55a4`, `tools/tla` tree `82515bb418753360eaf34aafc0501fb48c34a516`, and `xtask/src/model.rs` blob `2a78e6525fa26bbff3e1070794e1eadd294785e6` match the source under qualification byte for byte.

## Independent review

Three reviewers read `a7ff192a..8d9c7f07` against the surrounding code without building or booting it. One covered address spaces, memory objects, and spawn. One covered threads, time, FAT lookup, xtask paths, and the Rehome model. One covered DMA, the fenced drivers, VT-d, and storage. None found a defect. They left three observations.

- `1b6c5e84` also changed the default build. `e1000e::exchange` derives its deadline from the rounded world time and no longer raises the caller's time page.
- `model-check` runs none of `Rehome.cfg`, `Rehome.bounce.cfg`, or the three directed fault configurations. Only the separate runs below cover them.
- The `OpenAt` check from `2bb946d8` refuses a result equal to the starting directory. A FAT entry that names an ancestor's cluster still resolves. Writing one takes the boot volume the kernel itself loads from.

## Resume on the laptop

The paths below are relative to `~/wzk/bedrock`. The PIDs and counts are observations at handoff. Recheck each process and its working directory before acting. If a process is absent, inspect its log, `exit.code`, checksums, and checkpoints before deciding whether it needs recovery.

| Job | Path and live state at handoff |
| --- | --- |
| Exact `Rehome.cfg` | `rehome-default-8d9c7f07.TqJsUo/`, PID `2749555`, one worker. At 18:22 `tlc.log` showed 1,606,468 distinct states, 699,629 queued, depth 16. |
| Wider `Rehome.bounce.cfg` | `rehome-bounce-2bb946d8.dhYSZA/`, PID `2722290`, two workers. At 18:22 `tlc.log` showed 213,617,815 distinct states, 62,215,314 queued, depth 28. |
| Intel comparison | `intel-final-pipeline-8d9c7f07.NM8IpJ/`, PID `2947322`. `watch.log` showed 5.18 other busy cores and no quiet sample. |

```bash
cd ~/wzk/bedrock
ps -o pid,stat,etime,time -p 2722290,2749555,2947322
for pid in 2722290 2749555 2947322; do readlink "/proc/$pid/cwd"; done
tail -n 12 rehome-default-8d9c7f07.TqJsUo/tlc.log
tail -n 12 rehome-bounce-2bb946d8.dhYSZA/tlc.log
tail -n 12 intel-final-pipeline-8d9c7f07.NM8IpJ/watch.log
```

The two wider TLC runs checkpoint every ten minutes. Both were still exploring states, and neither queue has started to shrink. The exact run carries the three liveness properties and has added about 200,000 distinct states and 90,000 queued states an hour for seven hours. The bounce run checks invariants only and adds about 12 million distinct and 3 million queued states an hour. `Rehome.small.cfg` finished at 1,008,070 distinct states with the same properties. No finishing time can be projected for either wider run. The bounce run executes `2bb946d88877c551b95b4c84a69a3e3637b2fd5a`. Its config and predicates match current source. A source review found that the intervening normalization discards unobservable retired placement, link history, and completed scratch state. Record any eventual verdict against the actual tested revision. The changed fingerprints prevent checkpoint reuse across revisions. Preserve both wider results. The three directed controls in `rehome-directed-8d9c7f07.RtR0SA/` reached `Bound` for `no-recheck`, `Link` for `tip-teardown`, and `WriteBound` for `write-uncapped`.

### Intel 82574L

- Clean main fails on a quiet host. The ten clean samples in the diagnostics archive ran in windows with at most 0.06 other busy cores and CPU pressure below 1%. They measured 72.7, 82.7, 74.5, 81.4, 75.0, 85.3, 75.7, 81.7, 78.0, and 87.1%.
- The first run after an idle wait reads low. In each archived `A/X/X/A` set the first clean run measured 72.7–78.0% and the fourth 81.4–87.1%. The median kernel sample took 110 ms per processor in the first run and 134 ms in the fourth. The median fenced sample took 141 ms and 162 ms. Compare a variant with the clean run beside it.
- The 89.7% and 94.3% samples came from `aligned-and-clock.patch` in second and third position. Its store change covers only `witness_rt::Data::write`. `DirectSpan::write_at` in `wost` keeps the same `[u8; 8]` volatile store for the kernel executor, so the patch speeds one side of the ratio. Both read paths already load a packed word. Change both writers or neither.
- The return-path, inline, and gate-flag experiments measured 73.0–88.1%. Thin LTO failed on incompatible LLVM code models.
- `call-gap.log` splits a fenced batch on a quiet host. Ring 3 spends 72–101 µs between calls, entry to publication takes 5–8 µs, and completion to return takes 7–9 µs. The fenced call returns when the last descriptor of the batch completes, so the worker verifies 32 frames and prepares the next 32 after the device has finished. The kernel worker reaps completions each time an interrupt wakes it and spends 11–17 µs between batches.
- Wake to dispatch averaged 56–76 µs fenced and 24–44 µs in the kernel on the batches that blocked. `task::prepare` loads the kernel root when the idle task follows a blocked user thread and loads the user root again on wake. TCG has no PCID. That cost has not been measured separately.
- The candidate is `phase-0-10-user-return.2rKm44/pipeline-dma-guard.patch`, SHA-256 `912417bfae2e4ba9bb7d06bc30eeb57282adeaf975879789e880bdde96841f57`. It applies to `8d9c7f07`. The kernel executor and the fenced driver both run `Pair::exchange_bursts`, which publishes the next 32 frames before reaping the previous 32. It uses 72 descriptors and 74 pages, a new `E1000eAdvance` call that checks the prior batch, and whole-page DMA pairing. `pipeline-dma-guard-functional.log` records all 133,120 frames in each direction, four generations, and one kill. Its 81.6% median was taken at a load average of 38 and decides nothing. The matching detached Windows worktree is under `%TEMP%/bedrock-e1000e-pipeline-0a162e192cd0412d9925ab6844426257`. The earlier prototype `8c2ee67e` measured 78.7% and 82.1% under contention.
- `intel-final-pipeline-8d9c7f07.NM8IpJ/intel-alternating.py` waits for three samples at or below 1.20 other busy cores, pauses the two TLC jobs, and runs one discarded clean warm-up followed by clean main and the candidate in order `A/P/A/P/A/P/A`. It checks both trees against the revision and the candidate hash before each run. A built run takes about seven seconds, so the set needs about two quiet minutes. Keep every log, exit, and pressure file. The earlier `A/G/G/A` watcher in `phase-9-e1000e-pipeline.6uBK9x/` was stopped before it took a sample.
- If the three candidate runs pass and the clean runs beside them do not, land the candidate, record the decision, and qualify the resulting revision. Keep the existing throughput band and recovery bound. If the candidate misses, measure the root reload around the idle task next.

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
