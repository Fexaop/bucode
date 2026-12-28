# Benchmark: bucode vs rscode vs VS Code (matched configuration)

**Date:** 2026-12-25 · **Host:** AMD Ryzen 7 5800HS (16 threads), 15.0 GiB RAM, Linux 7.3.8-zen1-1-zen, Xvfb 1600×1000×24, warm file cache. 1-minute load was 1.6–3.1 during the startup run (3.14 just before it) and 2.59 before the typing run.

| Editor | Version | Binary |
|---|---|---|
| **bucode** | 0.2.0 (this repo, release build) | `target/release/bucode` (13.8 MiB) |
| **rscode** | 1.151.0.5 (official Linux x64 release) | `RSCode-linux-x64/rscode` (116 MiB) |
| **VS Code** | 1.150.0 (system Electron package) | `/usr/share/code/code` (214 MiB) |

> **Historical note (2026-12-28):** These 2026-12-25 rows predate the harness
> fixes listed in [README.md](README.md#method-revisions-and-historical-comparability)
> (sampler-before-launch, 5 ms quit polling, full environment isolation, metadata
> and openfile fixes), so do not compare new runs directly with them. Xvfb was
> not a controlled software-rendering environment (editors can initialize host
> GPU backends under it), and bucode's package/install sizes exclude its external
> Bun runtime required for the extension host; the current `footprint.py`
> reports that runtime separately.

## Matched configuration

Earlier runs were not like-for-like: bucode had no extensions installed, so
its extension host never started, while rscode and VS Code loaded their
bundled extensions and VS Code started its built-in AI machinery. In this run
all three editions get the same work:

- **Same workspace and settings.** `/tmp/rscode-probe` (the rscode checkout:
  2,787 files, 723 directories, commit `dafea1f`) with a fresh per-app
  profile. `User/settings.json` is `{"chat.disableAIFeatures": true}`.
  bucode uses `BUCODE_CONFIG_DIR=<data>/user-data` instead of `~/.config/bucode`.
- **No bundled extensions.**
  - VS Code gets `--builtin-extensions-dir <data>/builtin-extensions` (empty),
    `--shared-data-dir <data>/shared-data`, `--no-sandbox`,
    `--disable-dev-shm-usage`, `--disable-workspace-trust`, and
    `--disable-extension GitHub.copilot-chat` (rscode's documented Linux
    flags). Its built-in AI agent host still starts in 1.150 and is included
    in the timing/memory totals, with its own row below.
  - rscode gets `VSCODE_GPUI_EXTENSIONS=<data>/builtin-extensions` containing
    only `theme-defaults` and `theme-seti` from its own release. It refuses to
    open a window without its default colour and icon themes; these two
    packages contribute themes only and have no activation code.
  - bucode ships no built-in extensions.
- **The same test extension.** `bench/fixtures/extensions/bench-first-call` is
  installed in `<data>/user-data/extensions/` for every editor and activates
  at startup (`"activationEvents": ["*"]`). It awaits
  `vscode.commands.getCommands(true)` and writes a timestamp to
  `$BENCH_DATA/first-call`. All three start an extension host and activate
  that same extension during the measured launch.
- **Isolation and display.** Each editor gets its own profile and extension
  dirs. Every run uses a private Xvfb X11 display with real windows — never
  headless and never on the live niri/X11 desktop. One warm-up run per editor
  is not counted; measured rounds run the editors in random order. Rounds 1–3
  are long runs (idle and memory sampled 60–90 s after launch); rounds 4–6
  quit at ready for more startup samples.

## Results (startup, memory, idle, quit)

Medians. Timing from all 6 rounds; idle and memory from the 3 long rounds.
Method and definitions are rscode's (`docs/performance.md`, "Whole app,
measured from outside"), with extension activation measured in the same launch.
Raw data: [`results/2026-12-25.tsv`](results/2026-12-25.tsv) and
[`results/2026-12-25.meta.json`](results/2026-12-25.meta.json).

![Benchmark graph: bucode vs rscode vs VS Code (matched run, Apple scale)](results/2026-12-25.svg)

The chart is rendered by `bench/graph.py`. Its horizontal bars use an
**Apple scale** — a log-ratio transform where the smallest positive value of
each metric gets a 12 px baseline and every +10% step doubles the bar length
(`length = 12px · (1 + ln(v/min) / ln 1.1)`), so 10% differences are as visible
as a 2× difference on a linear axis instead of being flattened by the 50×
memory range.

| Metric | bucode 0.2.0 | rscode 1.151.0.5 | VS Code 1.150.0 |
|---|---:|---:|---:|
| First window (s) | **0.03** | 0.63 | 0.39 |
| Ready (s) | **0.17** | 1.10 | 3.99 |
| Extension first answer (s) | **0.05** | 0.89 | 1.53 |
| CPU until ready (s) | **0.23** | 1.16 | 6.50 |
| Quit (s) | **0.06** | 0.12 | 1.01 |
| Idle CPU, 60–90 s (% of a core) | **0.0** | 0.43 | 0.20 |
| Peak anonymous memory (MiB) | **24** | 119 | 744 |
| Peak RSS (MiB) | **82** | 317 | 1,754 |
| Sum of processes' peak RSS (MiB) | **86** | 361 | 1,857 |
| PSS at idle, 90 s (MiB) | **63** | 208 | 666 |
| — of which VS Code agent host (MiB) | 0 | 0 | 146 |
| PSS at idle excluding agent host (MiB) | **63** | 208 | 519 |
| Anonymous at idle (MiB) | **22** | 112 | 441 |
| RSS at idle (MiB) | **74** | 282 | 1,439 |
| Extension host PSS (MiB) | **38** | 53 | 52 |
| Processes at idle | **2** | 2 | 12 |
| inotify watches at idle | **722** | 725 | 758 |

`extension_s` is launch to the first answer the test extension gets: bucode's
shim answers `getCommands` inside the extension host, while rscode and VS Code
round-trip to the main thread. The bucode number still includes Bun startup
and extension module activation.

### Spread across rounds

| Metric | bucode 0.2.0 | rscode | VS Code |
|---|---|---|---|
| First window (s) | 0.021–0.032 | 0.601–0.893 | 0.376–0.409 |
| Ready (s) | 0.163–0.177 | 1.027–2.505 | 3.846–4.021 |
| Extension first answer (s) | 0.042–0.051 | 0.860–1.145 | 1.472–1.572 |
| Quit (s) | 0.061–0.063 | 0.121–0.184 | 0.621–1.176 |
| Peak RSS (MiB, 3 runs) | 82 | 316–317 | 1,754–1,837 |
| PSS at idle (MiB, 3 runs) | 63 | 208–220 | 660–745 |
| Agent host PSS (MiB, 3 runs) | 0 | 0 | 143–226 |
| Idle CPU (%, 3 runs) | 0.0–0.03 | 0.40–0.50 | 0.13–0.23 |

rscode's round 6 ready time (2.505 s) is an outlier; its other five rounds
were 1.027–1.275 s.

## Typing to first paint

Same matched profiles. Each editor opens a fresh 200-line plain-text file on a
private Xvfb display; after startup settles, `bench/typing.py` focuses the real
X11 window and injects 30 lower-case keys per run through XTEST. It measures
key press to the first XDamage event for the window (solid caret:
`"editor.cursorBlinking": "solid"`), and presses Ctrl+S at the end to verify
the typed text reached the buffer — all 9 measured runs saved the typed text.
3 measured rounds per editor after one warm-up; 90 key presses pooled per
editor. Raw data:
[`results/2026-12-25-typing.tsv`](results/2026-12-25-typing.tsv),
[`results/2026-12-25-typing.meta.json`](results/2026-12-25-typing.meta.json).

| Metric | bucode 0.2.0 | rscode | VS Code |
|---|---:|---:|---:|
| Typing to first paint, median (ms) | **4.88** | 30.50 | 8.78 |
| p95 (ms) | **7.39** | 36.49 | 15.05 |
| Max (ms) | **8.35** | 49.52 | 32.19 |
| Run medians (min–max, ms) | 4.77–4.92 | 29.84–31.17 | 7.58–9.43 |
| Key presses sampled | 90 | 90 | 90 |

This is key-to-first-paint on software-rendered Xvfb, not device input latency,
full frame time, or scroll frame time.

### Package size

| | bucode 0.2.0 | rscode | VS Code |
|---|---:|---:|---:|
| Release archive | 6.3 MiB (gzip of binary) | 153.9 MiB (`.tar.gz`) | 346.0 MiB (official Linux x64 `.tar.gz`) |
| On disk after install/extract | 13.8 MiB | 449 MiB | 959 MiB |
| Main executable | 13.8 MiB | 116 MiB | 214 MiB |

## How to read it

**bucode 0.2.0** runs one native process plus the Bun extension host (2
processes; host 38 MiB PSS) and reaches ready in 0.17 s, answering the test
extension in 0.05 s. Peak RSS is 82 MiB, PSS at idle 63 MiB, idle CPU 0.0%,
quit 0.06 s, and typing-to-paint median 4.88 ms.

- **vs VS Code:** ready **23× faster** (0.17 s vs 3.99 s), extension answer
  **32× earlier** (0.05 s vs 1.53 s), CPU until ready **29× lower** (0.23 s vs
  6.50 s), peak RSS **21× lower** (82 vs 1,754 MiB), PSS at idle **10.6×
  lower** (63 vs 666 MiB) or **8.2× lower** excluding VS Code's agent host
  (63 vs 519 MiB), quit **16× faster** (0.06 s vs 1.01 s), typing median
  **1.8× faster** (4.88 vs 8.78 ms), and 2 processes vs 12.
- **vs rscode:** ready **6.3× faster** (0.17 s vs 1.10 s), extension answer
  **18× earlier** (0.05 s vs 0.89 s), CPU until ready **5.2× lower** (0.23 s
  vs 1.16 s), peak RSS **3.9× lower** (82 vs 317 MiB), PSS at idle **3.3×
  lower** (63 vs 208 MiB), quit **2.0× faster** (0.06 s vs 0.12 s), typing
  median **6.3× faster** (4.88 vs 30.50 ms); same 2 processes and a smaller
  extension host (38 vs 53 MiB PSS).

**rscode 1.151.0.5** is the middle tier on startup and memory and beats VS
Code there: ready **3.6× faster** (1.10 s vs 3.99 s), CPU until ready **5.6×
lower** (1.16 s vs 6.50 s), peak RSS **5.5× lower** (317 vs 1,754 MiB), PSS
at idle **3.2× lower** (208 vs 666 MiB; **2.5×** excluding the agent host),
extension answer **1.7× earlier** (0.89 s vs 1.53 s), quit **8.2× faster**
(0.12 s vs 1.01 s), and nearly the same extension-host PSS (53 vs 52 MiB).
VS Code maps its first window sooner (0.39 s vs 0.63 s), idles lower (0.20%
vs 0.43% of a core) and paints typing faster (8.78 vs 30.50 ms median, 3.5×).

**VS Code 1.150.0** is still the heaviest: 12 processes, 1,754 MiB peak RSS,
666 MiB PSS at idle (146 MiB of it the 2-process built-in AI agent host),
6.50 CPU-seconds to ready (3.99 s), 52 MiB extension host, 1.01 s to quit, and
8.78 ms median typing-to-paint. Memory is stable; startup times are noisier on
this shared host, so ratios are directional.

## Context: earlier as-shipped run

Before this matched run, [`results/2026-12-25-shipped.tsv`](results/2026-12-25-shipped.tsv)
measured the same binaries with VS Code and rscode loading all bundled
extensions and bucode starting no extension host. It is kept for history, not
as a like-for-like comparison:

| Metric | bucode (shipped → matched) | rscode (shipped → matched) | VS Code (shipped → matched) |
|---|---|---|---|
| Ready (s) | 0.24 → 0.17 | 2.72 → 1.10 | 7.80 → 3.99 |
| Peak RSS (MiB) | 37 → 82 | 432 → 317 | 1,973 → 1,754 |
| PSS at idle (MiB) | 25 → 63 | 330 → 208 | 717 → 666 (519 without agent host) |
| Extension host PSS (MiB) | 0 → 38 | 112 → 53 | 80 → 52 |

![Shipped benchmark run graph (Apple scale)](results/2026-12-25-shipped.svg)

bucode's memory rise is the extension host now running the same test
extension (~38 MiB PSS, plus its share of the profile). rscode's and VS Code's
drops are their bundled extensions being off; VS Code still pays for its
built-in AI agent host. The 0.1.0 baseline
([`results/2026-12-24.tsv`](results/2026-12-24.tsv)) was also as-shipped (and
had no watcher, LSP, terminal, git or extension host) and is not comparable
either.

## Caveats

- **Matched extensions, not identical editors.** All three run their workbench
  core with no bundled extensions and the same test extension. bucode's core
  includes syntax highlighting, git SCM, the watcher, search and the LSP
  client; VS Code's core still includes Electron/Chromium, its debug and
  marketplace UI and the built-in agent host; rscode keeps two theme-only
  packages so it can open a window. Bundled language servers, debuggers, AI
  chat, git extension, grammars and other built-in extensions are off in all
  three. This measures core workbench + one identical extension, not full
  product scope.
- **VS Code agent host.** VS Code 1.150.0 starts its built-in
  `copilot-runtime` agent host (utility process + child) even with
  `chat.disableAIFeatures: true`, no built-in extensions and
  `--disable-extension GitHub.copilot-chat`. It is included in the total
  timing and memory numbers; its idle PSS is reported separately
  (`agenthost_pss_mib`) and excluded only in the derived `core_pss_mib` row.
- **`extension_s` bucode difference.** The fixture's `commands.getCommands`
  call is answered inside bucode's extension host shim, while VS Code and
  rscode answer it from the main thread. The bucode time therefore measures
  Bun host startup plus extension activation, not a main-thread round trip.
- **Typing metric limits.** Typing-to-first-paint uses XDamage on
  software-rendered Xvfb; it excludes physical input latency, full frame time
  and scroll frames, and the single plain-text file may not represent large
  tokenized edits.
- **Xvfb / no GPU.** All runs use a private Xvfb display (real X11 windows,
  software rendering); windows never appear on the live desktop and runs are
  not headless. Frame/typing times include software rendering.
- **Shared machine.** Load varied from 1.6 to 3.1 during the run (one rscode
  ready outlier, 2.505 s, is noted above). 3 long runs and 3 typing rounds
  give medians, not significance claims.
- **Not measured:** LSP responsiveness, terminal throughput, cold file cache,
  scroll frame time, long editing sessions, full `vscode` API coverage, and
  features bucode does not ship (debugger, marketplace, AI chat).

## Reproduce

```sh
cargo build --release

curl -L -o /tmp/RSCode-1.151.0.5-linux-x64.tar.gz \
  https://github.com/rokartur/rscode/releases/download/v1.151.0.5/RSCode-1.151.0.5-linux-x64.tar.gz
mkdir -p /tmp/rscode-release && tar xzf /tmp/RSCode-1.151.0.5-linux-x64.tar.gz -C /tmp/rscode-release

git clone --depth 1 https://github.com/rokartur/rscode /tmp/rscode-probe

python3 bench/bench.py --folder /tmp/rscode-probe --runs 6 --long-runs 3 \
  --out bench/results/2026-12-25.tsv
python3 bench/typing.py --runs 3 --keys 30 \
  --out bench/results/2026-12-25-typing.tsv
```

`bench/run.sh` wraps the startup run. `RSCODE`, `VSCODE` and `BUCODE` override
the binaries. Both scripts start a private Xvfb display by default; passing
`--no-xvfb` opens windows on the current `$DISPLAY` instead. See
[README.md](README.md) for the metric definitions and flags.
