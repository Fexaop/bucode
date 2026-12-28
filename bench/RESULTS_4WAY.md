# Four-way benchmark: bucode vs rscode vs VS Code vs Zed

**Date:** 2026-12-27 · **Host:** AMD Ryzen 7 5800HS with Radeon Graphics (16 logical CPUs),
15.0 GiB RAM, Linux `7.3.9-1-cachyos`, Xvfb 1600×1000×24, warm file cache.
1-minute load was 2.1–3.4 during the startup run (2.81 just before it), 2.15 before
scroll, 3.18 before 1 MiB typing, 3.25 before 500-line Rust typing, 2.47 before
plain-text typing, and 3.46 before large-file opening.

| Editor | Version | Binary |
|---|---|---|
| **bucode** | 0.2.0 (this repo, release build) | `target/release/bucode` (15.3 MiB) |
| **rscode** | 1.151.0.5 (official Linux x64 release) | `/tmp/rscode-release/RSCode-linux-x64/rscode` (115.8 MiB) |
| **VS Code** | 1.150.0 (system Electron package) | `/usr/share/code/code` (213.7 MiB) |
| **Zed** | 1.32.0 (system package) | `/usr/lib/zed/zed-editor` (303.2 MiB) |

This replaces the earlier three-way matched run in [`RESULTS.md`](RESULTS.md) for
current comparisons. The earlier run is kept as history.

> **Harness revision note (2026-12-28):** The 2026-12-27 rows below are kept as
> recorded. They predate harness fixes (sampler attached before app launch,
> 5 ms quit polling, isolated `HOME`/XDG dirs for every editor, `openfile.py`
> marker reset and VS Code extension-host PSS recovery), so re-run before
> comparing new results directly with these historical rows. Two prose
> corrections: Xvfb was not a controlled software-rendering setup (Zed selected
> the host NVIDIA GPU via Vulkan under Xvfb and rscode uses wgpu), so timings
> depend on host GPU/drivers; and bucode's 15.3 MiB install figure excludes its
> external Bun runtime (84.5 MiB for Bun 1.4.5 here, ~99.8 MiB total;
> `bench/footprint.py` now reports it separately).

## Matched configuration

All four editors open the same folder (`/tmp/rscode-probe`, the rscode checkout:
2,783 files, 717 directories) on a private Xvfb display with a fresh profile per
benchmark invocation. The VS Code-family editors get the same settings, no
bundled extensions, and the same test extension; Zed cannot load VS Code
extensions and therefore runs clean.

- **Same settings.** `User/settings.json` contains
  `{"chat.disableAIFeatures": true}`; typing and scroll add
  `"editor.cursorBlinking": "solid"` so a damage event comes from the edit or
  scroll rather than a blinking caret.
- **No bundled extensions.**
  - VS Code gets `--builtin-extensions-dir <data>/builtin-extensions` (empty),
    `--shared-data-dir <data>/shared-data`, `--no-sandbox`,
    `--disable-dev-shm-usage`, `--disable-workspace-trust`,
    `--disable-extension GitHub.copilot-chat`. Its built-in agent host
    (`copilot-runtime` plus its utility process) still starts in 1.150 and is
    included in totals, with its PSS broken out separately.
  - rscode gets `VSCODE_GPUI_EXTENSIONS=<data>/builtin-extensions` containing
    only `theme-defaults` and `theme-seti` from its own release, because it
    refuses to open a window without its default colour and icon themes.
  - bucode ships no built-in extensions.
  - Zed's `--user-data-dir` profile at `<data>/user-data/config/settings.json`
    sets `disable_ai: true`, `auto_update: false`, telemetry off,
    `auto_install_extensions: {"html": false}`, `suggest_extensions: false`,
    `session.trust_all_worktrees: true`, `title_bar.show_onboarding_banner:
    false`, and maps the solid caret to `cursor_blink: false`.
- **The same test extension.** `bench/fixtures/extensions/bench-first-call` is
  installed in bucode, rscode and VS Code and activates at launch
  (`"activationEvents": ["*"]`); it awaits `vscode.commands.getCommands(true)`
  and writes a timestamp to `$BENCH_DATA/first-call`. bucode's shim answers the
  call inside its extension host, while rscode and VS Code answer it from the
  main thread. **Zed does not implement the VS Code extension API**, so it
  runs without this fixture; its `extension_s` is n/a and its extension-host
  PSS is 0.
- **Isolation and order.** Each editor gets its own profile and extension
  directories. One warm-up run per editor is not counted; measured rounds run
  in a random order. Rounds 1–3 are long runs (idle and memory sampled
  60–90 s after launch); rounds 4–6 quit at ready for more startup samples.
  Typing and scroll use the same profiles on Xvfb; each also warms up once.

Raw data for every section is in [`results/`](results/) with a
`2026-12-27-4way` prefix; each TSV has matching `.meta.json` metadata.

## Startup, memory, idle and quit

Medians: timing from all 6 measured rounds; resource counts from the 3 long runs.
Definitions are rscode's (`docs/performance.md`, "Whole app, measured from
outside"), extended with per-process PSS, threads and open file descriptors.

![Startup, memory and idle benchmark graph](results/2026-12-27-4way.svg)

![Detailed resource benchmark graph](results/2026-12-27-4way-detail.svg)

The charts use the repository's **Apple scale** (log-ratio bars:
`12 px × (1 + ln(v/min)/ln(1.1))`), so each +10% doubles the bar length instead
of letting the 20× memory range flatten startup bars.

| Metric | bucode 0.2.0 | rscode 1.151.0.5 | VS Code 1.150.0 | Zed 1.32.0 |
|---|---:|---:|---:|---:|
| First window (s) | **0.03** | 0.61 | 0.49 | 0.29 |
| Ready (s) | **0.26** | 1.14 | 4.59 | 1.96 |
| Extension first answer (s) | **0.06** | 0.92 | 1.88 | n/a |
| CPU until ready (s) | **0.33** | 1.29 | 7.78 | 2.24 |
| Quit (s) | **0.07** | 0.07 | 1.14 | 0.07 |
| Idle CPU, 60–90 s (% of a core) | **0.0** | 0.9 | 0.2 | 0.5 |
| Peak anonymous memory (MiB) | **25** | 118 | 760 | 75 |
| Peak RSS (MiB) | **86** | 294 | 1,790 | 356 |
| Sum of processes' peak RSS (MiB) | **90** | 347 | 1,959 | 386 |
| PSS at idle, 90 s (MiB) | **68** | 249 | 710 | 320 |
| — of which VS Code agent host (MiB) | 0 | 0 | 163 | 0 |
| PSS at idle excluding agent host (MiB) | **68** | 249 | 546 | 320 |
| Anonymous at idle (MiB) | **23** | 111 | 457 | 75 |
| RSS at idle (MiB) | **78** | 277 | 1,472 | 345 |
| Main process PSS (MiB) | **28** | 196 | 95 | 320 |
| Largest process PSS (MiB) | 40 | 196 | 183 | **320** |
| Extension host PSS (MiB) | **40** | 53 | 53 | 0 |
| Processes at idle | 2 | 2 | 12 | **1** |
| Threads at idle | **20** | 63 | 239 | 81 |
| Open file descriptors at idle | **24** | 133 | 461 | 110 |
| inotify watches at idle | 716 | 719 | 752 | **714** |

### Spread across measured rounds

| Metric | bucode 0.2.0 | rscode | VS Code | Zed |
|---|---|---|---|---|
| First window (s) | 0.031–0.042 | 0.549–0.684 | 0.459–0.511 | 0.277–0.328 |
| Ready (s) | 0.250–0.271 | 1.014–2.673 | 4.399–9.015 | 1.932–1.969 |
| Extension first answer (s) | 0.056–0.073 | 0.834–1.003 | 1.719–1.982 | n/a |
| CPU until ready (s) | 0.31–0.37 | 1.14–1.37 | 7.18–8.31 | 2.12–2.29 |
| Quit (s) | 0.065–0.067 | 0.065–0.067 | 0.655–1.180 | 0.064–0.069 |
| Peak RSS (MiB, 3 runs) | 85–86 | 293–295 | 1,712–1,849 | 354–358 |
| PSS at idle (MiB, 3 runs) | 68–69 | 249–250 | 688–723 | 320–321 |
| Agent host PSS (MiB, 3 runs) | 0 | 0 | 148–177 | 0 |
| Idle CPU (%, 3 runs) | 0.0–0.0 | 0.83–0.93 | 0.13–0.23 | 0.53–0.60 |
| Threads / FDs | 20 / 24 | 63 / 133 | 239–240 / 460–467 | 81 / 108–112 |

Two rscode rounds reached ~2.65 s ready (its other rounds were 1.01–1.19 s), and
one VS Code round reached 9.02 s (its other rounds were 4.40–4.66 s). Those are
visible in the range above and in the raw TSV; medians are reported in the main
table. Memory, process/thread/FD counts and Zed timings were very stable.

### Key ratios

- **bucode vs rscode:** ready **4.4× faster** (0.26 vs 1.14 s), extension answer
  **15.8× earlier** (0.06 vs 0.92 s), CPU to ready **3.9× lower** (0.33 vs
  1.29 s), peak RSS **3.4× lower** (86 vs 294 MiB), PSS **3.7× lower** (68 vs
  249 MiB), threads **3.2× fewer** (20 vs 63), FDs **5.5× fewer** (24 vs 133).
- **bucode vs VS Code:** ready **17.8× faster** (0.26 vs 4.59 s), extension
  answer **32.2× earlier** (0.06 vs 1.88 s), CPU to ready **23.6× lower** (0.33
  vs 7.78 s), peak RSS **20.8× lower** (86 vs 1,790 MiB), PSS **10.4× lower**
  (68 vs 710 MiB; **8.0×** excluding the agent host: 68 vs 546 MiB), quit
  **17.2× faster** (0.07 vs 1.14 s), processes 2 vs 12, threads 20 vs 239, FDs
  24 vs 461.
- **bucode vs Zed:** ready **7.6× faster** (0.26 vs 1.96 s), CPU to ready
  **6.8× lower** (0.33 vs 2.24 s), peak RSS **4.1× lower** (86 vs 356 MiB), PSS
  **4.7× lower** (68 vs 320 MiB), threads **4.1× fewer** (20 vs 81), FDs
  **4.6× fewer** (24 vs 110). Zed starts one process and has no extension host;
  its extension first answer is not comparable.
- **rscode vs VS Code:** ready **4.0× faster** (1.14 vs 4.59 s), CPU to ready
  **6.0× lower** (1.29 vs 7.78 s), peak RSS **6.1× lower** (294 vs 1,790 MiB),
  PSS **2.9× lower** (249 vs 710 MiB; 2.2× excluding the agent host), quit
  **17.2× faster** (0.07 vs 1.14 s).
- **Zed vs VS Code:** ready **2.3× faster** (1.96 vs 4.59 s), peak RSS
  **5.0× lower** (356 vs 1,790 MiB), PSS **2.2× lower** (320 vs 710 MiB),
  single process vs 12.

## Typing to first paint

Each editor opens a fresh sample file on a private Xvfb display, waits until
startup is ready and (for VS Code-family editors) the test extension has
answered, then `bench/typing.py` focuses the X11 window and injects lower-case
keys with XTEST. The measured value is key press to the first XDamage event for
the window. At the end Ctrl+S is sent and the file is read back to verify that
the typed keys reached the buffer; **all measured runs saved the typed text**
(0 errors/timeouts across every scenario). The caret is solid. Each scenario
has one warm-up round; the numbers below pool all measured key presses.

### Plain text (200 lines, 9,090 bytes) — 5 rounds × 40 keys = 200 keys/editor

![Typing latency, plain text](results/2026-12-27-4way-typing-plain.svg)

| Metric | bucode 0.2.0 | rscode | VS Code | Zed |
|---|---:|---:|---:|---:|
| Median (ms) | **2.46** | 34.26 | 8.81 | 49.55 |
| p90 (ms) | **2.83** | 35.86 | 10.39 | 51.67 |
| p95 (ms) | **3.00** | 37.10 | 11.14 | 52.11 |
| p99 (ms) | **5.27** | 40.86 | 38.94 | 53.96 |
| Max (ms) | **6.02** | 42.27 | 42.03 | 63.33 |
| Min (ms) | 2.19 | 3.96 | 6.32 | 0.79 |
| Mean (ms) | **2.57** | 32.83 | 9.39 | 47.97 |
| Std dev (ms) | **0.46** | 5.91 | 5.04 | 7.20 |
| Run medians (min–max, ms) | 2.39–2.54 | 33.77–34.60 | 6.81–9.57 | 46.47–51.38 |

bucode's median typing-to-paint is **13.9× faster than rscode**, **3.6× faster
than VS Code**, and **20.1× faster than Zed**. VS Code paints ~3.9× faster than
rscode and ~5.6× faster than Zed in this scenario; VS Code's p99 has a
long tail (~39 ms) while bucode stays under 6.1 ms.

### 500-line Rust file (12,778 bytes) — 3 rounds × 30 keys = 90 keys/editor

![Typing latency, 500-line Rust](results/2026-12-27-4way-typing-rust.svg)

| Metric | bucode 0.2.0 | rscode | VS Code | Zed |
|---|---:|---:|---:|---:|
| Median (ms) | **3.71** | 34.29 | 9.98 | 50.57 |
| p90 (ms) | **5.17** | 35.66 | 23.02 | 52.13 |
| p95 (ms) | **5.81** | 36.66 | 24.61 | 55.54 |
| p99 (ms) | **6.59** | 44.49 | 43.76 | 62.78 |
| Max (ms) | **6.59** | 44.49 | 43.76 | 62.78 |
| Min (ms) | 3.47 | 2.58 | 6.81 | 5.61 |
| Mean (ms) | **4.05** | 33.50 | 13.90 | 50.32 |
| Std dev (ms) | **0.75** | 5.81 | 8.01 | 5.40 |
| Run medians (min–max, ms) | 3.69–3.75 | 34.10–34.44 | 9.43–13.50 | 50.32–50.92 |

Syntax highlighting adds ~1.25 ms to bucode's median (2.46 → 3.71 ms) and ~1.2 ms
to VS Code's (8.81 → 9.98 ms); rscode stays ~34 ms and Zed ~50 ms. VS Code's
tail is noticeably heavier on Rust (p95 24.61 ms vs 11.14 ms plain).

### ~1 MiB Rust file (40,945 lines, 1,048,742 bytes) — 3 rounds × 20 keys = 60 keys/editor

![Typing latency, 1 MiB Rust](results/2026-12-27-4way-typing-rust-large.svg)

| Metric | bucode 0.2.0 | rscode | VS Code | Zed |
|---|---:|---:|---:|---:|
| Median (ms) | **3.87** | 37.93 | 11.34 | 53.57 |
| p90 (ms) | **5.90** | 68.96 | 23.00 | 59.46 |
| p95 (ms) | **6.05** | 69.86 | 25.55 | 60.88 |
| p99 (ms) | **7.93** | 79.76 | 41.31 | 68.42 |
| Max (ms) | **7.93** | 79.76 | 41.31 | 68.42 |
| Min (ms) | 3.60 | 2.33 | 7.08 | 0.09 |
| Mean (ms) | **4.32** | 49.10 | 14.92 | 34.97* |
| Std dev (ms) | **0.92** | 17.43 | 8.51 | 27.21* |
| Run medians (min–max, ms) | 3.81–4.06 | 37.77–40.48 | 9.13–11.81 | 2.83–55.78* |

\* Zed's third measured round was bimodal: its run median was 2.83 ms, with
roughly half of its keys painting in ~2–3 ms and the rest much slower (round
p90 55.93 ms, max 60.88 ms, mean 23.76 ms); the other two rounds had medians
55.78 ms and 54.44 ms with tight ~59–60 ms p95. The pooled
mean/stdev/lower percentiles are therefore skewed by that one round; its p95
(60.88 ms), p99 (68.42 ms) and typical run medians are the more representative
figures. The same anomaly is visible as occasional isolated fast samples
(`min` 0.09–5 ms) in other Zed/XDamage runs. Because XDamage reports any damage
to the window, background syntax/tokenization repaints can be counted as a fast
"paint" on a large file; this is a measurement limitation of the XDamage probe,
not evidence of 0.1 ms rendering. bucode's run medians stayed within 3.81–4.06 ms.

The large file raises rscode's tail substantially (p95 36.66 → 69.86 ms,
p99 44.49 → 79.76 ms) and VS Code's median from 9.98 to 11.34 ms; bucode's median
goes from 3.71 to 3.87 ms. Relative to bucode: **9.8×** for rscode, **2.9×** for
VS Code, and **13.8×** for Zed on pooled median (using Zed's typical 54–56 ms
run medians, ~14×).

## Scroll to first paint

`bench/scroll.py` opens the 500-line Rust file, waits for startup/ready and
injects 30 wheel-down notches per run with XTEST, measuring wheel event to the
first XDamage paint. 3 measured rounds + 1 warm-up per editor, 90 notches per
editor, up-only with no leftover damage (solid caret). No timeouts/errors.

![Scroll latency, 500-line Rust](results/2026-12-27-4way-scroll.svg)

| Metric | bucode 0.2.0 | rscode | VS Code | Zed |
|---|---:|---:|---:|---:|
| Median (ms) | **4.48** | 35.27 | 9.29 | 50.29 |
| p90 (ms) | **6.51** | 36.47 | 11.07 | 51.84 |
| p95 (ms) | **6.66** | 37.26 | 12.90 | 53.48 |
| p99 (ms) | **8.50** | 39.96 | 21.63 | 58.04 |
| Max (ms) | **8.50** | 39.96 | 21.63 | 58.04 |
| Min (ms) | **3.77** | 18.55 | 6.46 | 39.95 |
| Mean (ms) | **4.87** | 34.70 | 9.70 | 49.75 |
| Std dev (ms) | **0.98** | 3.10 | 2.56 | 3.01 |
| Run medians (min–max, ms) | 4.47–4.50 | 34.82–35.44 | 9.16–9.45 | 50.24–50.66 |

bucode's scroll-to-first-paint median is **7.9× faster than rscode**, **2.1×
faster than VS Code**, and **11.2× faster than Zed**. Scroll p95 is 6.66 ms for
bucode, 12.90 ms for VS Code, 37.26 ms for rscode and 53.48 ms for Zed. This is
wheel-event-to-first-damage on Xvfb (editors may use host GPU backends; see
Caveats), not a full 60 Hz frame-time benchmark.

## Opening large files in the UI

`bench/openfile.py` launches each editor directly on a synthetic Rust file of
three sizes and measures launch to first window, CPU-settled ready, extension
first answer (VS Code-family only), CPU until ready, process-tree peak
anonymous/RSS, PSS at stop, process/thread/FD counts and quit time. Medians of
3 measured rounds after 1 warm-up round per scenario. The sample files are
written fresh for each run; the folder/path is opened directly rather than
launching the workspace.

### 500-line Rust (12,778 bytes)

| Metric | bucode 0.2.0 | rscode | VS Code | Zed |
|---|---:|---:|---:|---:|
| First window (s) | **0.06** | 0.59 | 0.49 | 0.29 |
| Ready (s) | **0.06** | 1.18 | 4.40 | 1.95 |
| Extension first answer (s) | **0.05** | 0.91 | 1.78 | n/a |
| CPU until ready (s) | **0.10** | 1.36 | 7.63 | 1.35 |
| Quit (s) | **0.07** | 0.07 | 0.66 | 0.07 |
| Peak RSS (MiB) | **90** | 371 | 1,865 | 355 |
| Peak anonymous (MiB) | **33** | 127 | 846 | 80 |
| PSS at stop (MiB) | **80** | 323 | 1,102 | 330 |
| Processes / threads / FDs | **2 / 31 / 25** | 2 / 74 / 133 | 12 / 245 / 460 | 1 / 83 / 117 |

Ready ranges across the 3 rounds: bucode 0.06–0.12 s, rscode 1.10–2.62 s,
VS Code 4.37–6.14 s, Zed 1.62–2.33 s.

### 1 MiB Rust (40,945 lines, 1,048,742 bytes)

| Metric | bucode 0.2.0 | rscode | VS Code | Zed |
|---|---:|---:|---:|---:|
| First window (s) | **0.06** | 0.60 | 0.49 | 0.30 |
| Ready (s) | **0.12** | 2.46 | 4.46 | 1.62 |
| Extension first answer (s) | **0.04** | 1.01 | 1.84 | n/a |
| CPU until ready (s) | **0.12** | 1.70 | 7.88 | 1.81 |
| Quit (s) | **0.07** | 0.07 | 0.66 | 0.07 |
| Peak RSS (MiB) | **101** | 389 | 1,891 | 398 |
| Peak anonymous (MiB) | **45** | 145 | 871 | 123 |
| PSS at stop (MiB) | **87** | 338 | 1,128 | 373 |
| Processes / threads / FDs | **2 / 31 / 25** | 2 / 74 / 133 | 12 / 245 / 460 | 1 / 84 / 118 |

Ready ranges: bucode 0.12 s (all rounds), rscode 1.57–2.66 s, VS Code
4.46–4.61 s, Zed 1.56–2.21 s. rscode's median is pulled up by two ~2.5–2.7 s
rounds; its fast round was 1.57 s.

### 5 MiB Rust (203,809 lines, 5,242,882 bytes)

| Metric | bucode 0.2.0 | rscode | VS Code | Zed |
|---|---:|---:|---:|---:|
| First window (s) | **0.03** | 0.91 | 0.50 | 0.32 |
| Ready (s) | **0.06** | 2.17 | 5.78 | 2.91 |
| Extension first answer (s) | **0.06** | 1.85 | 2.01 | n/a |
| CPU until ready (s) | **0.08** | 2.52 | 8.34 | 5.70 |
| Quit (s) | **0.07** | 0.14 | 0.67 | 0.07 |
| Peak RSS (MiB) | **134** | 447 | 1,904 | 729 |
| Peak anonymous (MiB) | **75** | 216 | 890 | 442 |
| PSS at stop (MiB) | **102** | 375 | 1,140 | 664 |
| Processes / threads / FDs | **2 / 32 / 25** | 2 / 74 / 133 | 12 / 244 / 458 | 2 / 115 / 126 |

Ready ranges: bucode 0.06–0.08 s, rscode 1.64–2.22 s, VS Code 5.62–7.07 s, Zed
2.50–5.52 s (one ~5.5 s outlier). Opening the 5 MiB file costs bucode +44 MiB
peak RSS over the 500-line file (90 → 134 MiB), vs rscode +76 MiB (371 → 447),
VS Code +39 MiB (1,865 → 1,904) and Zed +374 MiB (355 → 729); bucode's ready
time barely moves (0.06 s), while Zed's median rises from 1.95 s to 2.91 s.

![Opening 5 MiB Rust](results/2026-12-27-4way-openfile-rust-5m.svg)
![Opening 1 MiB Rust](results/2026-12-27-4way-openfile-rust-1m.svg)
![Opening 500-line Rust](results/2026-12-27-4way-openfile-rust-500.svg)

For bucode's rope-backed model without UI, the separate microbenchmark in
[`RESULTS_LARGE_FILES.md`](RESULTS_LARGE_FILES.md) measures 25 MiB (539,901
lines) opening in ~101 ms with ~82 MiB peak RSS, mid-file single-char edits at
~0.25 ms, and linear search/save behavior. That is a model-only benchmark and is
not directly comparable to the whole-editor numbers above.

## Install footprint

`bench/footprint.py` sums file sizes (logical bytes; filesystem allocation can
differ) over each installation. bucode is a single executable; rscode is the
extracted release directory; VS Code is `/usr/share/code`; Zed is `/usr/lib/zed`
plus `/usr/bin/zeditor`.

| Editor | Version | Executable | Install footprint | Files |
|---|---|---:|---:|---:|
| **bucode** | 0.2.0 | **15.3 MiB** (16,018,560 B) | **15.3 MiB** (16,018,560 B) | **1** |
| rscode | 1.151.0.5 | 115.8 MiB (121,421,280 B) | 421.9 MiB (442,395,349 B) | 10,472 |
| VS Code | 1.150.0 | 213.7 MiB (224,128,248 B) | 950.7 MiB (996,864,313 B) | 3,295 |
| Zed | 1.32.0 | 303.2 MiB (317,924,104 B) | 306.1 MiB (321,016,712 B) | 2 |

bucode's single binary is **27.6× smaller** than rscode's install tree,
**62.2× smaller** than VS Code's, and **20.0× smaller** than Zed's. That
comparison excludes bucode's required external Bun runtime (84.5 MiB for Bun
1.4.5 on this machine): including it, bucode is ~99.8 MiB, still ~4.2× smaller
than rscode, ~9.5× smaller than VS Code and ~3.1× smaller than Zed. `bench/footprint.py`
now reports the external runtime and total separately; the 2026-12-27 TSV has
only `install_bytes`. rscode's archive is mostly bundled assets/resources; VS
Code's install includes Electron and built-in product resources; Zed ships one
large Rust binary plus its CLI wrapper.

## How to read it

**bucode 0.2.0** starts two processes (native UI + Bun extension host) and is
fastest or near-fastest on every measured axis: 0.26 s ready, 0.06 s extension
answer, 0.33 CPU-s, 86 MiB peak RSS, 68 MiB PSS at idle, 20 threads, 24 FDs,
0.07 s quit, 2.46 ms plain typing median (3.00 ms p95), 3.71 ms on 500-line Rust,
3.87 ms on 1 MiB Rust, 4.48 ms scroll median, and a 15.3 MiB single-binary
install. Opening a 5 MiB Rust file reaches ready in 0.06 s at 134 MiB peak RSS /
102 MiB PSS.

**rscode 1.151.0.5** is the middle tier on startup/memory and beats VS Code
there: ready 1.14 s (4.0× faster than VS Code), peak RSS 294 MiB (6.1× lower),
PSS 249 MiB (2.9× lower), 2 processes, 63 threads, 133 FDs, 421.9 MiB install.
Its typing/scroll-to-paint medians are ~34–35 ms, slower than VS Code's
~9–10 ms and far behind bucode's 2–4 ms; its large-file typing tail is the
heaviest (p95 69.86 ms on 1 MiB Rust).

**VS Code 1.150.0** is the heaviest editor here: 4.59 s ready (median; one 9 s
outlier), 7.78 CPU-s to ready, 12 processes, 239 threads, 461 FDs, 1,790 MiB
peak RSS, 710 MiB PSS at idle (163 MiB is its built-in agent host; 546 MiB
excluding it), 1.14 s quit, and a 950.7 MiB install. Its typing (8.81 ms plain)
and scroll (9.29 ms median) are much faster than rscode's and Zed's, though
still ~3–4× slower than bucode's.

**Zed 1.32.0** has a lean startup/memory profile for a third-party editor: 0.29 s
first window, 1.96 s ready, 1 process, 356 MiB peak RSS, 320 MiB PSS, 81
threads, 110 FDs, 306 MiB install. It cannot run the VS Code test extension, so
its extension activation is n/a and its extension-host memory is 0. On this Xvfb
setup its typing and scrolling paint at ~50 ms median (VS Code ~9–10 ms,
rscode ~34–35 ms, bucode ~2–4 ms); the near-50 ms band appears to reflect its
Xvfb frame pacing and render path (see Caveats), and one large-file typing round
had a bimodal fast/slow paint pattern.

## Caveats and limits

- **Xvfb is not a controlled software-rendering environment.** All runs use
  `Xvfb 1600×1000×24` with no window manager/compositor. That isolates windows
  and makes probes unambiguous, but editors may still initialize host GPU
  backends under Xvfb: Zed selected the host NVIDIA GPU via Vulkan, and rscode
  renders through wgpu. Frame/typing/scroll timings therefore depend on the
  host GPU, drivers and Xvfb setup and are not hardware-normalized or the same
  as a physical compositor at 60/120/144 Hz. Repeated medians near
  ~16.7/33.3/50 ms (rscode ~34 ms, Zed ~50 ms) may reflect Xvfb/editor frame
  pacing and damage scheduling; the ranking here is the ranking *on this
  harness*, not a claim about physical input-to-photon latency.
- **Matched extensions, not identical editors.** bucode, rscode and VS Code run
  their workbench core with no bundled extensions and the same test extension;
  rscode keeps two theme-only packages so a window opens; VS Code retains
  Electron/Chromium and its built-in agent host. Zed runs clean because it has no
  VS Code extension API. Bundled language servers, debuggers, AI chat, git
  extension, grammars and other built-in extensions are off everywhere except
  the VS Code built-in agent host. This compares core workbench + one identical
  extension where supported, not full product scope.
- **VS Code's agent host.** `copilot-runtime` and its utility process start in
  1.150 even with `chat.disableAIFeatures: true`, no built-in extensions and
  `--disable-extension GitHub.copilot-chat`. They are included in all totals;
  `agenthost_pss_mib` and `core_pss_mib` break out their PSS.
- **XDamage typing/scroll metric.** XDamage fires on any damage to the window,
  including background syntax/tokenization or notification repaints. That can
  produce occasional fast samples or a bimodal round on a large syntax file
  (notably Zed's 1 MiB Rust round 3). Typical run medians and p95/p99 are more
  robust than a pooled mean on those runs. It measures key/wheel to first-damage,
  not device input latency or full frame time.
- **Peak RSS vs PSS.** `peak_rss_mib` is the sampled sum of `VmRSS` across
  processes and double-counts shared pages (especially Electron); PSS divides
  shared pages among users and is the better footprint comparison at idle.
  Per-process peaks and main/largest PSS are included in the raw TSV for
  attribution.
- **Warm cache and shared host timing.** File cache is warm; no cold-cache or
  long editing session is measured. Startup times are noisier than memory on a
  shared host (load 2.1–3.4), as shown by the rscode/VS Code outliers above;
  the load is recorded in every `.meta.json` and raw TSV (`max_load`).
- **Zed's profile path.** With `--user-data-dir`, Zed reads settings from
  `<user-data-dir>/config/settings.json`; the profile was isolated there with
  AI, telemetry, auto-update, extension suggestions/auto-install and onboarding
  disabled, workspaces pre-trusted, and caret solid for interactive tests.

## Reproduce

```sh
cargo build --release

# Startup, memory, idle and quit (6 measured rounds, 3 long; ~20 min)
python3 bench/bench.py --folder /tmp/rscode-probe \
  --apps bucode,rscode,vscode,zed --runs 6 --long-runs 3 \
  --idle-from 60 --idle-seconds 30 \
  --out bench/results/2026-12-27-4way.tsv

# Typing: plain text (200 lines), Rust 500 lines, Rust ~1 MiB
python3 bench/typing.py --apps bucode,rscode,vscode,zed --runs 5 --warmup 1 \
  --keys 40 --scenario plain \
  --out bench/results/2026-12-27-4way-typing-plain.tsv
python3 bench/typing.py --apps bucode,rscode,vscode,zed --runs 3 --warmup 1 \
  --keys 30 --scenario rust \
  --out bench/results/2026-12-27-4way-typing-rust.tsv
python3 bench/typing.py --apps bucode,rscode,vscode,zed --runs 3 --warmup 1 \
  --keys 20 --scenario rust-large \
  --out bench/results/2026-12-27-4way-typing-rust-large.tsv

# Scroll: 30 wheel notches per run on the 500-line Rust file
python3 bench/scroll.py --apps bucode,rscode,vscode,zed --runs 3 --warmup 1 \
  --scrolls 30 --out bench/results/2026-12-27-4way-scroll.tsv

# Opening large files in the UI (500 lines, ~1 MiB, ~5 MiB Rust)
python3 bench/openfile.py --apps bucode,rscode,vscode,zed --runs 3 --warmup 1 \
  --scenarios rust-500,rust-1m,rust-5m \
  --out bench/results/2026-12-27-4way-openfile.tsv

# Install footprint
python3 bench/footprint.py --apps bucode,rscode,vscode,zed \
  --out bench/results/2026-12-27-4way-footprint.tsv
```

Graphs are produced with `bench/graph.py` (for example
`python3 bench/graph.py bench/results/2026-12-27-4way.tsv`); openfile graphs use
`--scenario rust-5m` (etc.) with `--metrics window_s,ready_s,cpu_s,quit_s,peak_rss_mib,pss_mib,threads,fds`.

## Artifacts

- Raw TSV + metadata:
  - [`results/2026-12-27-4way.tsv`](results/2026-12-27-4way.tsv) / `.meta.json`
  - [`results/2026-12-27-4way-typing-plain.tsv`](results/2026-12-27-4way-typing-plain.tsv) / `.meta.json`
  - [`results/2026-12-27-4way-typing-rust.tsv`](results/2026-12-27-4way-typing-rust.tsv) / `.meta.json`
  - [`results/2026-12-27-4way-typing-rust-large.tsv`](results/2026-12-27-4way-typing-rust-large.tsv) / `.meta.json`
  - [`results/2026-12-27-4way-scroll.tsv`](results/2026-12-27-4way-scroll.tsv) / `.meta.json`
  - [`results/2026-12-27-4way-openfile.tsv`](results/2026-12-27-4way-openfile.tsv) / `.meta.json`
  - [`results/2026-12-27-4way-footprint.tsv`](results/2026-12-27-4way-footprint.tsv) / `.meta.json`
- Charts: [`2026-12-27-4way.svg`](results/2026-12-27-4way.svg),
  [`2026-12-27-4way-detail.svg`](results/2026-12-27-4way-detail.svg),
  [`2026-12-27-4way-typing-plain.svg`](results/2026-12-27-4way-typing-plain.svg),
  [`2026-12-27-4way-typing-rust.svg`](results/2026-12-27-4way-typing-rust.svg),
  [`2026-12-27-4way-typing-rust-large.svg`](results/2026-12-27-4way-typing-rust-large.svg),
  [`2026-12-27-4way-scroll.svg`](results/2026-12-27-4way-scroll.svg),
  [`2026-12-27-4way-openfile-rust-500.svg`](results/2026-12-27-4way-openfile-rust-500.svg),
  [`2026-12-27-4way-openfile-rust-1m.svg`](results/2026-12-27-4way-openfile-rust-1m.svg),
  [`2026-12-27-4way-openfile-rust-5m.svg`](results/2026-12-27-4way-openfile-rust-5m.svg).
