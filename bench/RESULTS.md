# Benchmark: bucode vs rscode vs VS Code

**Date:** 2026-12-25 · **Host:** AMD Ryzen 7 5800HS (16 threads), 15.0 GiB RAM, Linux 7.3.8-zen1-1-zen, Xvfb 1600×1000×24, warm file cache. 1-minute load was 2.5–3.7 during the run (same range as the 0.1 baseline).

| Editor | Version | Binary |
|---|---|---|
| **bucode** | 0.2.0 (this repo, release build) | `target/release/bucode` (13.8 MiB) |
| **rscode** | 1.151.0.5 (official Linux x64 release) | `RSCode-linux-x64/rscode` (116 MiB) |
| **VS Code** | 1.150.0 (system Electron package) | `/usr/share/code/code` (214 MiB) |

All three opened the same folder — the rscode repository checkout (2,787 files, 723 directories, commit `dafea1f`) — with their own user-data dir, an empty extensions dir, `{"chat.disableAIFeatures": true}` and, for VS Code, rscode's documented Linux flags (`--no-sandbox --disable-dev-shm-usage --disable-extension GitHub.copilot-chat`, plus `--disable-workspace-trust` for both VS Code and rscode). One warm-up run each, then **6 measured rounds** in randomised order, all completed without errors. Rounds 1–3 were long runs (memory and idle CPU sampled 60–90 s after launch); rounds 4–6 quit at ready for more startup samples.

Method and definitions are **rscode's own** (`docs/performance.md`, "Whole app, measured from outside"): first mapped window >400 px, ready = start of the first 2 s after the window with the process tree under 10% of a core per 0.5 s, CPU at ready including exited children, `WM_DELETE_WINDOW` quit time, peak RSS/anonymous memory sampled every 50 ms, settled PSS/RSS at idle, extension-host PSS. The harness is in this directory ([README](README.md)); raw data is in [`results/2026-12-25.tsv`](results/2026-12-25.tsv).

## Results (bucode 0.2.0)

Medians. Timing from all 6 rounds; idle and memory from the 3 long rounds.

| Metric | bucode 0.2.0 | rscode 1.151.0.5 | VS Code 1.150.0 |
|---|---:|---:|---:|
| First window (s) | **0.03** | 0.84 | 0.49 |
| Ready (s) | **0.24** | 2.72 | 7.80 |
| CPU until ready (s) | **0.28** | 3.38 | 16.68 |
| Quit (s) | **0.06** | 0.19 | 0.90 |
| Idle CPU, 60–90 s (% of a core) | **0.0** | 0.57 | 0.20 |
| Peak anonymous memory (MiB) | **16** | 178 | 939 |
| Peak RSS (MiB) | **37** | 432 | 1,973 |
| Sum of processes' peak RSS (MiB) | **41** | 492 | 2,255 |
| PSS at idle, 90 s (MiB) | **25** | 330 | 717 |
| Anonymous at idle (MiB) | **16** | 171 | 493 |
| RSS at idle (MiB) | **30** | 399 | 1,506 |
| Extension host PSS (MiB) | **0** (host not started: no extensions installed) | 112 | 80 |
| Processes at idle | **1** | 2 | 12 |
| inotify watches at idle | **722** | 725 | 759 |

### Spread across rounds

| Metric | bucode 0.2.0 | rscode | VS Code |
|---|---|---|---|
| First window (s) | 0.031–0.042 | 0.723–1.681 | 0.460–0.565 |
| Ready (s) | 0.242–0.342 | 2.441–3.215 | 5.885–9.103 |
| Quit (s) | 0.063–0.065 | 0.189–0.191 | 0.474–1.193 |
| Peak RSS (MiB, 3 runs) | 37 | 431–432 | 1,972–1,976 |
| PSS at idle (MiB, 3 runs) | 25–26 | 329–332 | 715–721 |
| Idle CPU (%, 3 runs) | 0.0 | 0.57–0.63 | 0.2–0.3 |

### Package size

| | bucode 0.2.0 | rscode | VS Code |
|---|---:|---:|---:|
| Release archive | 6.3 MiB (gzip of binary) | 153.9 MiB (`.tar.gz`) | 346.0 MiB (official Linux x64 `.tar.gz`) |
| On disk after install/extract | 13.8 MiB | 449 MiB | 959 MiB |
| Main executable | 13.8 MiB | 116 MiB | 214 MiB |

Not like-for-like: bucode ships the workbench, LSP client, PTY terminal, git SCM, watcher, async search and Bun extension host, but no bundled language servers or VS Code extensions; the extension host is started lazily and was not started here (no extensions installed).

## How to read it

**bucode 0.2.0** is still one native process, but no longer feature-minimal: startup now starts a recursive file watcher (722 inotify watches, more than the 0.1 core's 0) and git status, and initializes the syntax/LSP/extension hooks. It reaches ready in **0.24 s** (0.28 CPU-seconds), peaks at **37 MiB RSS / 25 MiB PSS**, idles at **0.0%** CPU, and quits in **0.06 s**.

- vs **rscode**: ready **11× faster** (0.24 s vs 2.72 s), CPU to ready **12× lower**, peak RSS **11.7× lower** (37 vs 432 MiB), PSS at idle **13× lower**, quit **3.0× faster**, first window **27× earlier**; same watch coverage (722 vs 725 watches).
- vs **VS Code**: ready **32× faster** (0.24 s vs 7.80 s), CPU to ready **60× lower**, peak RSS **53× lower**, PSS at idle **29× lower**, quit **14× faster**, 1 process vs 12; window maps **16× earlier**.
- **vs its own 0.1 baseline** (see below): ready 0.05 → 0.24 s, CPU 0.03 → 0.28 s, peak RSS 27 → 37 MiB, watches 0 → 722. That delta is the cost of the services added in 0.2 (watcher, git status, LSP/extension scaffolding), still far below the other editors while doing more local work than 0.1.

**rscode 1.151.0.5** remains the middle tier and beats VS Code on almost everything except first-window and idle CPU:

- ready **2.9× faster** (2.72 s vs 7.80 s), CPU until ready **4.9× lower** (3.38 s vs 16.68 s)
- peak RSS **4.6× lower** (432 MiB vs 1,973 MiB), PSS at idle **2.2× lower** (330 MiB vs 717 MiB)
- quit **4.7× faster** (0.19 s vs 0.90 s), 2 processes vs 12
- **First window goes to VS Code** here (0.49 s vs 0.84 s), and VS Code idles slightly lower in this run (0.20% vs 0.57% of a core).

**VS Code 1.150.0** is still the heaviest: 12 processes, ~2 GiB peak RSS, ~16.7 CPU-seconds before ready, and ~0.9 s to quit. Its memory, ready and CPU numbers move noticeably between runs on this host (compare the 0.1 baseline below: 4.40 s ready, 10.45 CPU-s, 1,975 MiB peak RSS); medians from one 6-round run are directional, not a significance claim.

## Previous run: bucode 0.1.0 baseline (2026-12-24)

The 0.1.0 core (no watcher, LSP, terminal, git, extension host, wrap/fold) measured against the same rscode and VS Code builds on a comparable load (2–3.5):

| Metric | bucode 0.1.0 | rscode 1.151.0.5 | VS Code 1.150.0 |
|---|---:|---:|---:|
| First window (s) | **0.02** | 0.75 | 0.38 |
| Ready (s) | **0.05** | 2.08 | 4.40 |
| CPU until ready (s) | **0.03** | 2.46 | 10.45 |
| Quit (s) | **0.06** | 0.19 | 1.16 |
| Idle CPU (% of a core) | **0.0** | 0.47 | 0.17 |
| Peak RSS (MiB) | **27** | 381 | 1,975 |
| PSS at idle (MiB) | **23** | 315 | 722 |
| Processes at idle | **1** | 2 | 12 |
| inotify watches at idle | **0** | 721 | 755 |

Raw data: [`results/2026-12-24.tsv`](results/2026-12-24.tsv). The 0.1 run measured an earlier rscode clone (2,778 files / 719 directories) and package sizes: bucode archive 4.1 MiB / 9.3 MiB on disk; rscode archive 153.9 MiB / 421.9 MiB on disk; VS Code archive 346.0 MiB / 950.7 MiB on disk.

### Cross-check against rscode's published numbers

rscode's [v1.151.0.5 release notes](https://github.com/rokartur/rscode/releases/tag/v1.151.0.5) measure RSCode 1.151.0.5 vs VS Code 1.151.1 on an Apple M1 Max (macOS 27.3) opening the 21,627-file VS Code checkout:

| Metric | rscode (macOS, theirs) | VS Code (macOS, theirs) | rscode (Linux, ours, 0.2 run) | VS Code (Linux, ours, 0.2 run) |
|---|---:|---:|---:|---:|
| Ready (s) | 2.46 | 14.40 | 2.72 | 7.80 |
| CPU until ready (s) | 2.07 | 10.77 | 3.38 | 16.68 |
| Quit (s) | 0.22 | 1.16 | 0.19 | 0.90 |
| Peak RSS (MiB) | 348 | 1,979 | 432 | 1,973 |
| RSS at 90 s (MiB) | 322 | 1,373 | 399 | 1,506 |
| Extension host (MiB) | 85 (footprint) | 107 (footprint) | 112 (PSS) | 80 (PSS) |

Memory and quit are in the same range; VS Code's ready time is lower here because the workspace is 8× smaller than their VS Code checkout and the OS differs.

## Caveats

- **Scope.** bucode 0.2.0 has a watcher, LSP client, PTY terminal, git SCM, async search, wrap/fold/multi-cursor and a Bun extension host, but no debugger and only a subset of the `vscode` API; no extensions or language servers were installed for this startup/idle benchmark, so rscode/VS Code are still doing more (bundled grammars, extension host activation, built-in services). Compare large-file and scroll micro-benchmarks separately in [`RESULTS_LARGE_FILES.md`](RESULTS_LARGE_FILES.md).
- **Xvfb / no GPU.** All three rendered on a private Xvfb display (software rendering); startup and memory are affected only modestly, frame times were not measured here.
- **Shared machine.** Other desktop processes ran during the benchmark; load was 2.5–3.7 for the 0.2 run (2–3.5 for 0.1). Ready/CPU vary by ~20–60% run to run for rscode and VS Code (e.g. VS Code ready 4.40 s in the 0.1 run vs 7.80 s here); memory is stable.
- **3 long runs** (not the 6 rscode's statistical check uses) — enough for a medians table, not for a significance claim.
- **Not measured:** extension activation latency (`extension_s` in rscode's harness), typing/frame latency, cold cache, terminal throughput, LSP latency.
- **VS Code agent host.** On this system, VS Code 1.150.0 starts its built-in `copilot-runtime` agent host even with `chat.disableAIFeatures: true` and `--disable-extension GitHub.copilot-chat`; it is included in VS Code's process tree and memory above, as shipped.

## Reproduce

```sh
cargo build --release

curl -L -o /tmp/RSCode-1.151.0.5-linux-x64.tar.gz \
  https://github.com/rokartur/rscode/releases/download/v1.151.0.5/RSCode-1.151.0.5-linux-x64.tar.gz
mkdir -p /tmp/rscode-release && tar xzf /tmp/RSCode-1.151.0.5-linux-x64.tar.gz -C /tmp/rscode-release

git clone --depth 1 https://github.com/rokartur/rscode /tmp/rscode-probe

python3 bench/bench.py --folder /tmp/rscode-probe --runs 6 --long-runs 3 \
  --out bench/results/2026-12-25.tsv
```

`bench/run.sh` wraps the last step. `RSCODE`, `VSCODE` and `BUCODE` override the binaries. See [README.md](README.md) for the metric definitions and flags.
