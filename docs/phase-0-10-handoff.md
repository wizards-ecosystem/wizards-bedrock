# Bedrock Phase 0–10 handoff

Updated December 12, 2026, 22:50 MST. Qualification is open on `3c315d60e0251294c63922724c12cd09ca63e81c`. A qualification run of that revision is in progress on the laptop and finishes unattended. Four things remain: read that run's verdicts, settle the Intel 82574L throughput gate, boot both VMware machines for this revision, and close the two wider Rehome runs. Phase 11 and release publication are separate work.

## Source

- `main` is this document on top of `3c315d60`. That commit is the only source change since `8d9c7f07`, the revision the earlier qualification covered. It lets each processor's idle task keep the user root it finds loaded (D-887) and adds `models/IdleRoot.tla` with three mutations.
- The `libs` tree is `2e95c27bdb9e5a8453c14269564bead0d7a681fe` at both revisions, so the Verus result for all 12 roots on `8d9c7f07` covers `3c315d60`.
- The results and evidence archives for `8d9c7f07` are listed with their hashes in this file at `9be06085`.
- The owner's untracked `Bedrock-a7ff192a-Handoff.md` is unchanged, SHA-256 `50893d793295605d425a47f4cbbcaf667a2b13d368aa7de9859fd2efe0a31066`. This document replaces what it asked for.
- Read [AGENTS.md](../AGENTS.md) first. Builds and test tiers run on the laptop. Leave `RUSTFLAGS` unset.

## Reviews

- Three reviewers read `a7ff192a..8d9c7f07` against the surrounding code without building it: address spaces, memory objects and spawn; threads, time, FAT lookup, xtask paths and the Rehome model; DMA, fenced drivers, VT-d and storage. None found a defect.
- They left three observations. `1b6c5e84` also changed the default build: `e1000e::exchange` derives its deadline from the rounded world time and no longer raises the caller's time page. `model-check` runs none of `Rehome.cfg`, `Rehome.bounce.cfg` or the three directed fault configurations. The `OpenAt` check from `2bb946d8` refuses only a result equal to the starting directory, so a FAT entry naming an ancestor's cluster still resolves; writing one takes the boot volume the kernel loads from.
- Two reviewers read the idle-root change. The first found that a switch off a kept root cleared the published root before loading the next, so a reclaim on another processor could free tables still loaded. `3c315d60` loads the kernel root first, and `IdleRoot.early-unpublish.cfg` is that defect as a mutation. The second found no remaining defect, and its three tightenings are in the commit.

## Running on the laptop

Paths are relative to `~/wzk/bedrock`. The run was started with `tools/qualify.sh 3c315d60e0251294c63922724c12cd09ca63e81c models vmware vmware-shipped quiet ci four drivers`. It works in the clean checkout `phase-0-10-qualification-97e9ff4d.41B0C1/source` with the target directory `phase-0-10-qualification.1k2w5m/target`. Each step writes `qualification-3c315d60/<step>.log`, `.exit` and `.host`, and `qualification-3c315d60.out` lists the exits in order.

```bash
cd ~/wzk/bedrock
cat qualification-3c315d60.out
grep -a "record v7 verdict\|FAILED\|^error" qualification-3c315d60/ci.log qualification-3c315d60/four.log
grep -aE "^\[xtask\] .*(median|exchanged)|^error" qualification-3c315d60/drivers.log
```

| Step | State at 22:45 |
| --- | --- |
| `models` | Exit 1 because I stopped its last configuration. The first 45 matched, the four `IdleRoot` ones among them. `Rehome.small.cfg` was stopped after 84 minutes at 3,680,540 generated states to free the laptop. It took 5 h 11 min on `9d38b89a`, where it passed, and `models/Rehome.tla`, `models/Rehome.small.cfg` and `tools/tla` have the same object ids there and at `3c315d60`. |
| `vmware`, `vmware-shipped` | Exit 0. Both machines are in the checkout's `vm/` directory with empty identity-tagged transcripts. |
| `quiet`, `ci`, `four`, `drivers` | Pending. The laptop was quiet when they began. Expect them to end between 00:45 and 01:15 on December 13. |

- An earlier attempt at load 20–30 is in `qualification-3c315d60/first-attempt/`. The release self-test passed 46/46 and `test-boot --release --four-cpus` passed. The debug self-test passed 45/46: `calls echo on both paths` failed, and its server witness exited 18 instead of 0. That check waits at most two seconds for the server to map the client's lent page. The release kernel passed it twice in the same run. The quiet rerun decides whether this was load. If it fails on a quiet laptop, treat it as a regression from `3c315d60` and start where the client world's death unmaps the lent page from the server's space while a processor idles on the server's root.
- The run holds `~/wzk/quiet.until` and removes it when it exits. It stops the two TLC jobs with `SIGSTOP` and continues them at exit.
- `rehome-default-safety-8d9c7f07.KiqJ5B/` holds `Rehome.cfg` without its three liveness properties, PID `2957204`, two workers. At 21:14 it showed 31,087,724 distinct states, 11,769,266 queued, depth 23, and no violation. It replaces the exact run, which carried the properties, reached 1,766,320 distinct states in eight hours and was stopped. `Rehome.small.cfg` remains the liveness evidence.
- `rehome-bounce-2bb946d8.dhYSZA/` is unchanged, PID `2722290`. At 21:14 it showed 244,476,677 distinct states, 70,113,326 queued, depth 29, and no violation.

## Intel 82574L

- Clean `8d9c7f07` fails because it sits at the band's edge. Nineteen clean runs on a quiet or nearly quiet laptop on December 12 had a median of 0.879 and ranged from 0.792 to 1.008. One run scatters by about 0.06, so compare pooled per-processor medians over at least four runs a side. The first run after an idle wait reads low and should be discarded.
- The kept idle root is worth about five points. Over sixteen samples a side the fenced median fell from 180 ms to 167 ms while the in-kernel median stayed near 160 ms, which moves the ratio of medians from 0.89 to 0.94. Whether one run of the gate passes on `3c315d60` is in `drivers.log`.
- The two-burst pipeline is rejected. On a quiet laptop it measured 0.738, 0.751 and 0.934 beside clean runs at 0.893, 0.829, 0.819 and 0.801. It shortens both sides and leaves the same fixed cost between them. The patch stays at `phase-0-10-user-return.2rKm44/pipeline-dma-guard.patch`, SHA-256 `912417bfae2e4ba9bb7d06bc30eeb57282adeaf975879789e880bdde96841f57`. The Windows worktree is gone.
- Ruled out by measurement or by reading the generated code: the witness copy routines, which compile to word moves; a root reload on ordinary kernel entry, since QEMU TCG runs with shared kernel mappings; device interrupts landing in ring 3, which a counter showed never happens.
- What remains is ordinary per-call cost that TCG amplifies. A trivial kernel call costs about 7 µs round trip. `E1000eExchange` spends 6–8 µs from entry to publication and 7–9 µs from completion to return. A fenced sample takes about 650 timer interrupts and 700–900 timer arms against 70–90 and 120–150 for the in-kernel worker, because the scheduler arms a 1 ms clock-page refresh while a program's thread runs. Disabling that refresh was worth about one more point.
- If the gate still misses, the next candidates in measured order are the per-call bookkeeping in `e1000e::exchange` and `thread::refresh_clock`, then the refresh tick. Keep the existing band and recovery bound.
- `intel-bench/run.py OUT ORDER TREE=SRC:TARGET...` waits for a quiet laptop, pauses the TLC jobs, runs `e1000e-check` over the trees in the given order and prints kernel and fenced milliseconds per processor. `--timings` adds the interval lines. `intel-root-reload-8d9c7f07.t4FJDW/` holds every experiment tree, patch and log from December 12, including the instrumented counters in `counts-instrumentation.patch`.

## VMware Workstation

Workstation 17.6.3 is on the Windows desktop. `tools/vmware_boot.py MACHINE_DIR WORK_DIR self-test|shipped` runs there with Python. It copies the machine, boots the copy headless with `vmrun`, waits on the serial transcript, and for the shipped kernel types `help` and `ls` over a password-protected VNC console and saves the screen. A dry run on a copy of the `8d9c7f07` shipped machine settled with four processors and rendered the banner, `help`, and `ls` listing `HELLO.TXT`, `BIG.BIN` and `DATA/`. Its screen and transcript are in `tools/vmware-dry-run-8d9c7f07/`.

1. Copy `phase-0-10-qualification-97e9ff4d.41B0C1/source/vm/self-test` and `vm/shipped` to the desktop with `tools/vmware_boot.py`.
2. Run the script once for each machine into a new work directory. Keep each work directory.
3. Copy each work directory's `serial-*.log` over the empty transcript of the same name in the laptop checkout's `vm/` directory.
4. Run `tools/qualify.sh 3c315d60e0251294c63922724c12cd09ca63e81c qualify-vmware qualify-vmware-shipped`. Both must exit 0. If the source changes first, regenerate both machines with the `vmware` and `vmware-shipped` steps.

## Close

1. `ci`, `four` and `drivers` exit 0 on the final revision, or each failure has a recorded cause and fix that was then qualified.
2. Both VMware validators exit 0 and the shipped screen is saved.
3. Stop both Rehome runs when the rest is done. Record their depth, distinct states and the absence of a violation beside the Rehome paragraph in `docs/architecture.md`, and state there that liveness is checked at `Rehome.small.cfg` only.
4. Delete this document and the laptop worktrees `idle-root-check/source` and `intel-root-reload-8d9c7f07.t4FJDW/source` with `git -C repo worktree remove`.

## Laptop

- The laptop is The-Wizards-Wand, user `limb06`. The desktop trusts its host key under its LAN address and not under its name. `ssh -v The-Wizards-Wand` prints the address. The login shell is fish, so send scripts with `ssh ... bash -s`.
- The pinned toolchain is under `~/wzk/ci-home/rustup` and the QEMU wrapper under `~/wzk/bedrock/qemu-wrap/bin`. `tools/qualify.sh` sets both.
- Another project's test fleet shares the laptop under `~/wzk/slots`. Do not touch it. Its sessions honour `~/wzk/quiet.until`: while the epoch second in that file is in the future, no new job of theirs starts, running jobs finish, and a file older than three hours is ignored. Their night cycle runs from 22:00 to about 05:00 and checks the file before it starts. Write the file for a window, remove it afterwards, and tell their session when it is gone.
