# Benchmark: bucode vs rscode vs VS Code

**Date:** 2026-12-24 · **Host:** AMD Ryzen 7 5800HS (16 threads), 15.0 GiB RAM, Linux 7.3.8-zen1-1-zen, Xvfb 1600×1000×24, warm file cache. 1-minute load was 2–3.5 during the run (shared desktop).

| Editor | Version | Binary |
|---|---|---|
| **bucode** | 0.1.0 (this repo, release build) | `target/release/bucode` (9.3 MiB) |
| **rscode** | 1.151.0.5 (official Linux x64 release) | `RSCode-linux-x64/rscode` |
| **VS Code** | 1.150.0 (system Electron package) | `/usr/share/code/code` |

All three opened the same folder — the rscode repository checkout (2,778 files, 719 directories) — with their own user-data dir, an empty extensions dir, `{"chat.disableAIFeatures": true}` and, for VS Code, rscode's documented Linux flags (`--no-sandbox --disable-dev-shm-usage --disable-extension GitHub.copilot-chat`, plus `--disable-workspace-trust` for both VS Code and rscode). One warm-up run each, then **6 measured rounds** in randomised order. Rounds 1–3 were long runs (memory and idle CPU sampled 60–90 s after launch); rounds 4–6 quit at ready for more startup samples.

Method and definitions are **rscode's own** (`docs/performance.md`, "Whole app, measured from outside"): first mapped window >400 px, ready = start of the first 2 s after the window with the process tree under 10% of a core per 0.5 s, CPU at ready including exited children, `WM_DELETE_WINDOW` quit time, peak RSS/anonymous memory sampled every 50 ms, settled PSS/RSS at idle, extension-host PSS. The harness is in this directory ([README](README.md)); raw data is in [`results/2026-12-24.tsv`](results/2026-12-24.tsv).

## Results

Medians. Timing from all 6 rounds; idle and memory from the 3 long rounds.

| Metric | bucode | rscode | VS Code |
|---|---:|---:|---:|
| First window (s) | **0.02** | 0.75 | 0.38 |
| Ready (s) | **0.05** | 2.08 | 4.40 |
| CPU until ready (s) | **0.03** | 2.46 | 10.45 |
| Quit (s) | **0.06** | 0.19 | 1.16 |
| Idle CPU, 60–90 s (% of a core) | **0.0** | 0.47 | 0.17 |
| Peak anonymous memory (MiB) | **15** | 182 | 948 |
| Peak RSS (MiB) | **27** | 381 | 1,975 |
| Sum of processes' peak RSS (MiB) | **27** | 443 | 2,178 |
| PSS at idle, 90 s (MiB) | **23** | 315 | 722 |
| Anonymous at idle (MiB) | **15** | 171 | 478 |
| RSS at idle (MiB) | **27** | 347 | 1,490 |
| Extension host PSS (MiB) | — (none) | 89 | 81 |
| Processes at idle | **1** | 2 | 12 |
| inotify watches at idle | **0** | 721 | 755 |

### Spread across rounds

| Metric | bucode | rscode | VS Code |
|---|---|---|---|
| First window (s) | 0.021–0.031 | 0.62–1.47, one 3.62 outlier | 0.37–0.51 |
| Ready (s) | 0.043–0.052 | 1.89–2.12, one 5.36 outlier | 4.33–4.77 |
| Quit (s) | 0.061–0.064 | 0.184–0.189 | 0.63–1.32 |
| Peak RSS (MiB, 3 runs) | 27 | 381–382 | 1,972–1,984 |
| PSS at idle (MiB, 3 runs) | 22–23 | 315–316 | 545–723 |
| Idle CPU (%, 3 runs) | 0.0 | 0.47–0.50 | 0.10–0.33 |

One rscode round (window 3.62 s, ready 5.36 s) was an outlier; the median uses the other five. VS Code's settled PSS varies between 545 and 723 MiB across its three long runs while its peak RSS is stable around 1,975 MiB; the cause of the spread was not isolated. The median is shown with the spread for that reason.

### Package size

| | bucode | rscode | VS Code |
|---|---:|---:|---:|
| Release archive | 4.1 MiB (gzip of binary) | 153.9 MiB (`.tar.gz`) | 346.0 MiB (official Linux x64 `.tar.gz`) |
| On disk after install/extract | 9.3 MiB | 421.9 MiB | 950.7 MiB |
| Main executable | 9.3 MiB | 116 MiB | 214 MiB |

Not like-for-like: bucode currently ships a workbench and editor core; rscode and VS Code ship extension hosts, language services, terminals and grammars.

## How to read it

**bucode** is a single native process with no extension host, no file watcher (0 inotify watches), no language services and a hand-written lexer. Its cost is visible in the same metrics: 0.05 s to ready, 0.03 CPU-seconds, 27 MiB peak RSS, 23 MiB PSS, 1 process, 0.0% idle CPU and 0.06 s to quit. That is the floor of the BUI stack on this machine, roughly **44× faster to ready than rscode** and **94× faster than VS Code**, with **14× less peak RSS than rscode / 73× less than VS Code** — but it is doing far less work.

**rscode 1.151.0.5** (VS Code rebuilt in Rust with a Bun extension host) is the middle tier here and still ahead of VS Code on almost every metric on Linux:

- ready **2.1× faster** (2.08 s vs 4.40 s), CPU until ready **4.3× lower** (2.46 s vs 10.45 s)
- peak RSS **5.2× lower** (381 MiB vs 1,975 MiB), PSS at idle **2.3× lower** (315 MiB vs 722 MiB)
- quit **6.2× faster** (0.19 s vs 1.16 s), 2 processes vs 12
- it starts 721 inotify watches against VS Code's 755 (both watch the workspace)
- **First window goes to VS Code here** (0.38 s vs 0.75 s): VS Code maps its window before its work is done, rscode takes longer to show a window but settles 2.1 s sooner. On rscode's macOS release benchmark rscode also wins first window (1.22 s vs 3.29 s); the order flips on this Linux/Xvfb run.
- **Idle CPU goes slightly to VS Code** in this run (0.17% vs 0.47% of a core). rscode's v1.151.0.5 table reports 0.1% for rscode and 0.6% for VS Code on macOS; the source of the 0.47% here was not isolated (whole tree: main process + Bun extension host).

**VS Code 1.150.0** is the heaviest by a wide margin: 12 processes, an extension host plus its built-in agent host (`copilot-runtime`, still started despite the AI-disable setting and `--disable-extension GitHub.copilot-chat`), ~2 GiB peak RSS and ~10.5 CPU-seconds before it is idle. It does map its window early (0.38 s), and its memory and quit numbers line up closely with rscode's published macOS table despite the different OS.

### Cross-check against rscode's published numbers

rscode's [v1.151.0.5 release notes](https://github.com/rokartur/rscode/releases/tag/v1.151.0.5) measure RSCode 1.151.0.5 vs VS Code 1.151.1 on an Apple M1 Max (macOS 27.3) opening the 21,627-file VS Code checkout:

| Metric | rscode (macOS, theirs) | VS Code (macOS, theirs) | rscode (Linux, ours) | VS Code (Linux, ours) |
|---|---:|---:|---:|---:|
| Ready (s) | 2.46 | 14.40 | 2.08 | 4.40 |
| CPU until ready (s) | 2.07 | 10.77 | 2.46 | 10.45 |
| Quit (s) | 0.22 | 1.16 | 0.19 | 1.16 |
| Peak RSS (MiB) | 348 | 1,979 | 381 | 1,975 |
| RSS at 90 s (MiB) | 322 | 1,373 | 347 | 1,490 |
| Extension host (MiB) | 85 (footprint) | 107 (footprint) | 89 (PSS) | 81 (PSS) |

Memory and quit match closely; rscode's ready time is in the same range; VS Code's ready time is lower here because the workspace is 8× smaller than their VS Code checkout and the OS differs.

## Caveats

- **Scope.** bucode does not yet have extension support, terminals, LSP, debugging, file watching or a grammar engine. Comparing it head-to-head with rscode/VS Code measures the cost of that missing feature mass, not two equal products. The next honest comparison is after those services exist in bucode.
- **Xvfb / no GPU.** All three rendered on a private Xvfb display (software rendering); window mapping and startup are affected only modestly, frame times were not measured.
- **Shared machine.** Other desktop processes ran during the benchmark; load was 2–3.5. Times vary by ~20–50% run to run (see the rscode outlier); memory is stable.
- **3 long runs** (not the 6 rscode's statistical check uses) — enough for a medians table, not for a significance claim.
- **Not measured:** extension activation latency (`extension_s` in rscode's harness), typing/frame latency, scrolling, large-file open, search, terminal throughput, cold cache.
- **VS Code agent host.** On this system, VS Code 1.150.0 starts its built-in `copilot-runtime` agent host even with `chat.disableAIFeatures: true` and `--disable-extension GitHub.copilot-chat`; it is included in VS Code's process tree and memory above, as shipped.

## Reproduce

```sh
cargo build --release

curl -L -o /tmp/RSCode-1.151.0.5-linux-x64.tar.gz \
  https://github.com/rokartur/rscode/releases/download/v1.151.0.5/RSCode-1.151.0.5-linux-x64.tar.gz
mkdir -p /tmp/rscode-release && tar xzf /tmp/RSCode-1.151.0.5-linux-x64.tar.gz -C /tmp/rscode-release

git clone --depth 1 https://github.com/rokartur/rscode /tmp/rscode-probe

python3 bench/bench.py --folder /tmp/rscode-probe --runs 6 --long-runs 3 \
  --out bench/results/2026-12-24.tsv
```

`bench/run.sh` wraps the last step. `RSCODE`, `VSCODE` and `BUCODE` override the binaries. See [README.md](README.md) for the metric definitions and flags.
