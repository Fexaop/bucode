# Benchmark harness

Compares **bucode**, **rscode**, **VS Code** and **Zed** on Linux with the
whole-app methodology from rscode's [`docs/performance.md`](https://github.com/rokartur/rscode/blob/main/docs/performance.md)
("Whole app, measured from outside"), in a matched configuration: no bundled
extensions, the same workspace and settings, and the same test extension
installed and activated in bucode, rscode and VS Code. Zed does not implement
the VS Code extension API, so it runs with an isolated clean profile and no
test extension (its `extension_s` is n/a and extension-host metrics are 0).
Typing latency, wheel scroll latency, UI large-file opening and install
footprint have dedicated scripts.

Current four-way results for this machine and versions:
[RESULTS_4WAY.md](RESULTS_4WAY.md). The earlier three-way matched run is kept in
[RESULTS.md](RESULTS.md).

## Files

| File | Purpose |
|---|---|
| `bench.py` | Runner: launches each editor on a private Xvfb display, measures startup, idle CPU, memory, threads/FDs and quit, prints the median table and writes a TSV. |
| `sampler.py` | Process-tree sampler: CPU log every 50 ms, peak anonymous/RSS, per-process peaks, settled PSS/anonymous/RSS, inotify watches, extension-host and agent-host PSS. Adapted from rscode's `port/tools/perf/bench-memory.py` (Apache-2.0). |
| `window.py` | X11 probe: lists wide mapped top-level windows, waits for a new one, sends `WM_DELETE_WINDOW`, reports window geometry. Uses a before/after diff, because BUI's X11 host does not set `_NET_WM_PID` (rscode's probe matches on that property). |
| `interactive.py` | Shared X11 input/paint probe (XTEST keys/wheel + XDamage), synthetic sample generators, percentile helpers. Lives under a non-`typing` name so `bench/typing.py` does not shadow Python's stdlib. |
| `typing.py` | Typing-to-first-paint benchmark: real X11 window on Xvfb, XTEST key injection, XDamage timing, Ctrl+S buffer check; scenarios `plain`, `rust`, `rust-large`; writes TSV/meta with percentiles. |
| `scroll.py` | Scroll-to-first-paint benchmark: wheel notches via XTEST, XDamage timing on the 500-line Rust sample; writes TSV/meta with percentiles. |
| `openfile.py` | UI large-file open benchmark: launches editors directly on 500-line, ~1 MiB and ~5 MiB Rust files and measures ready time, extension answer, CPU, peak memory, PSS, processes/threads/FDs and quit. |
| `footprint.py` | Installed footprint: logical bytes and file counts for each executable/install tree, plus bucode's external Bun runtime. |
| `run.sh` | One-shot startup run (builds release bucode with `--locked`, calls `bench.py` for all four editors). |
| `large_file.py` | Large-file microbenchmark orchestrator: builds/runs `src/bin/largefile-bench.rs` per size and writes `RESULTS_LARGE_FILES.md`. |
| `graph.py` | Renders benchmark TSVs as dark horizontal grouped-bar SVG charts with the "Apple scale" (log-ratio: +10% = 2× bar length); supports latency/openfile summaries and `--scenario`. |
| `largefile-bench.rs` | (in `src/bin/`) Rope-backed `TextDocument` benchmark: open, highlight, edits, undo/redo, find, save, line access, peak RSS. |
| `scroll-bench.rs` | (in `src/bin/`) Headless BUI scroll-frame probe: opens a generated Rust-like file and reports average/p50/p95/max scroll+layout+draw frame time. |
| `fixtures/extensions/bench-first-call/` | Test extension installed in bucode, rscode and VS Code (not Zed): records launch to the first answer from the main thread (`extension_s`). |
| `results/` | Raw TSV (`<date>.tsv`), metadata (`<date>.meta.json`), SVG charts and docs. |

Python 3 standard library only; no packages to install.

## Requirements

- Linux with `libX11.so.6`, `libXtst.so.6`, `libXdamage.so.1`, `Xvfb` and Python 3
- Bun on `PATH` (tested 1.4.5) for bucode's extension host (rscode bundles its
  own copy in its release tree; `footprint.py` accounts for bucode's external
  runtime separately)
- A release bucode: `cargo build --locked --release`
- rscode Linux x64 release:
  `https://github.com/rokartur/rscode/releases/download/v1.151.0.5/RSCode-1.151.0.5-linux-x64.tar.gz`
  extracted to `/tmp/rscode-release/RSCode-linux-x64/` (`RSCODE=` overrides)
- VS Code, binary at `/usr/share/code/code` (`VSCODE=` overrides; other layouts use `code`'s Electron binary)
- Zed, binary at `/usr/lib/zed/zed-editor` (`ZED=` overrides; version detection uses `zeditor --version` when present)
- The folder all editors open, e.g. a shallow clone of rscode:
  `git clone --depth 1 https://github.com/rokartur/rscode /tmp/rscode-probe`

## Run

```sh
cargo build --locked --release
python3 bench/bench.py --folder /tmp/rscode-probe --runs 6 --long-runs 3
```

Quick smoke test (about a minute; wait at least 15 s so VS Code's agent host
has started):

```sh
python3 bench/bench.py --runs 1 --long-runs 1 --warmup 0 --idle-from 15 --idle-seconds 3 --out /tmp/bench-smoke.tsv
```

Useful flags: `--apps bucode,rscode,vscode,zed` (subset; all four are the
default), `--warmup N`, `--seed N`, `--idle-from S`, `--idle-seconds S`,
`--max-load L`, `--no-xvfb` (use the current `$DISPLAY`, which opens windows on
the live desktop), `--keep` (keep per-app logs and process dumps). `BUCODE`,
`RSCODE`, `VSCODE` and `ZED` override the binaries. Runs use a private Xvfb
display by default: real X11 windows, never on the active desktop and never
headless. Each benchmark script writes a sibling `.meta.json` atomically,
recording its scheduling inputs (seed, warm-up count, load limits), settings,
load before the run and the SHA-256 of every editor binary; `footprint.py` also
records bucode's external Bun runtime so results identify the exact builds and
inputs.

## What each editor gets

Apples to apples — matched profile for each editor:

1. **Fresh profile.** Its own `user-data` dir for all its runs, created per
   benchmark invocation, with `User/settings.json` containing
   `{"chat.disableAIFeatures": true}`. bucode gets
   `BUCODE_CONFIG_DIR=<dir>/user-data`, so it uses the same settings and
   `<dir>/user-data/extensions` instead of `~/.config/bucode`. Every editor also
   gets an isolated `HOME` and `XDG_{CONFIG,DATA,CACHE,STATE}_HOME` under the
   scratch directory, inherited `VSCODE_*` / `ELECTRON_RUN_AS_NODE` variables
   are cleared, and Electron is pinned to X11
   (`ELECTRON_OZONE_PLATFORM_HINT=x11`).
2. **No bundled extensions.**
   - VS Code gets `--builtin-extensions-dir <dir>/builtin-extensions` (empty),
     plus `--no-sandbox --disable-dev-shm-usage --disable-extension
     GitHub.copilot-chat --disable-workspace-trust --shared-data-dir
     <dir>/shared-data`. Its built-in agent host (`copilot-runtime`) still
     starts in 1.150; it is part of the totals and broken out separately.
   - rscode gets `VSCODE_GPUI_EXTENSIONS=<dir>/builtin-extensions` containing
     only `theme-defaults` and `theme-seti` from its own release: it refuses
     to open a window without its default colour and icon themes. Those two
     packages contribute only themes and have no activation code.
   - bucode ships no built-in extensions.
   - Zed runs with `--user-data-dir <dir>/user-data` and its isolated
     environment, and a settings file at
     `<user-data>/config/settings.json` (Zed's path when `--user-data-dir` is
     set) that disables AI, telemetry, auto-update, extension suggestions and
     the HTML auto-install, pre-trusts workspaces and maps the solid caret to
     `cursor_blink: false` for interactive runs.
3. **The same test extension.** `bench/fixtures/extensions/bench-first-call`
   is copied into `<dir>/user-data/extensions/` for bucode, rscode and VS Code
   and declares `"activationEvents": ["*"]`. Its `activate` awaits
   `vscode.commands.getCommands(true)` and writes the timestamp to
   `$BENCH_DATA/first-call`. All three therefore start an extension host and
   activate the same extension at launch. **Zed does not implement the VS Code
   extension API**, so it gets no fixture; its `extension_s` is n/a and
   extension-host PSS is 0.

rscode and VS Code receive:

```text
--disable-workspace-trust --user-data-dir <dir>/user-data
--extensions-dir <dir>/user-data/extensions <FOLDER>
```

bucode receives only `<FOLDER>` plus `BUCODE_CONFIG_DIR` and an isolated
`HOME` under the scratch directory, so its VS Code extension discovery does
not pick up the host user's personal `~/.vscode/extensions`. Zed receives
`--user-data-dir <dir>/user-data <FOLDER>` plus its isolated environment.

One warm-up run per editor is not counted. Measured rounds run the editors in
a random order. Rounds 1..`--long-runs` measure idle CPU and memory between
`--idle-from` and `--idle-from + --idle-seconds` after launch; the remaining
rounds quit as soon as the tree is ready, for more startup samples. The file
cache is warm.

## Metrics and definitions

Same definitions as rscode's `port/tools/perf/bench`:

| Metric | Definition |
|---|---|
| `window_s` | Launch to the first mapped, non-override-redirect top-level X11 window wider than 400 px. |
| `ready_s` | Launch to the start of the first 2 s after the window in which the process tree used under 10% of a core in every 0.5 s. |
| `extension_s` | Launch to the first answer the test extension gets from the main thread (rscode's definition; timed here in the same launch, so the extension host contributes to the startup and memory numbers of all three). VS Code and rscode answer the fixture's `getCommands` from the main thread; bucode's shim answers it in the extension host, so its number measures Bun host startup plus module activation. |
| `cpu_s` | CPU time of the process tree at ready, including exited children (`utime + stime + cutime + cstime`). |
| `idle_pct` | CPU of the tree between `idle_from` and `idle_from + idle_seconds` after launch, as % of one core. |
| `quit_s` | `WM_DELETE_WINDOW` to the window until every tracked process of the tree is gone. |
| `peak_anonymous_mib`, `peak_rss_mib` | Largest sampled sum of `RssAnon` / `VmRSS` over the tree during the long run. |
| `process_peaks_rss_mib` | Sum over processes of each process's own `VmHWM`. |
| `pss_mib`, `anonymous_mib`, `rss_mib` | Settled sums from `smaps_rollup` / `status` at the end of the idle window. PSS divides shared pages among their users (Linux's equivalent of footprint). |
| `main_pss_mib`, `largest_process_pss_mib` | PSS of the launched main process and of the single largest process in the tree at the end of the idle window. |
| `exthost_pss_mib` | PSS of extension-host processes at the end of the idle window. rscode: the `bun ... bootstrap-exthost.js` process. bucode: `bun .../exthost/<hash>/host.js`. VS Code: the pid its main log reports for the extension host, because Electron rewrites `/proc/<pid>/cmdline` on Linux. Zed: 0 (no extension host). |
| `agenthost_pss_mib` | PSS of VS Code's built-in agent-host processes at the end of the idle window: the utility process VS Code prints as `[AgentHost:stderr] (node:PID)` plus any `copilot-runtime` child. 0 for bucode, rscode and Zed. |
| `core_pss_mib` | `pss_mib - agenthost_pss_mib` (derived; excludes only VS Code's AI agent host). |
| `processes` | Processes in the tree at the end of the idle window. |
| `threads` | Total threads in the tree (`/proc/<pid>/task`) at the end of the idle window. |
| `fds` | Open file descriptors in the tree (`/proc/<pid>/fd`) at the end of the idle window. |
| `watches` | inotify watches held by the tree (shown in the raw TSV). |

Typing-to-first-paint, scroll-to-first-paint, UI large-file opening and install
footprint are measured separately by `typing.py`, `scroll.py`, `openfile.py` and
`footprint.py` (see below). Not measured: LSP/server request latency, terminal
throughput, cold file cache, or long editing sessions (bucode's rope-only model
microbenchmark is in `RESULTS_LARGE_FILES.md`).

## Notes and limits

- **Private Xvfb display** (`1600x1000x24`, no window manager) keeps windows
  off the live desktop and makes the window probe unambiguous: the editors
  render real X11 windows, never headless and never on the active Wayland/niri
  or X11 session. Xvfb has no compositor, but it is not a controlled
  software-rendering environment: editors can initialize host GPU backends
  under it (for example Zed selected the host NVIDIA Vulkan device under Xvfb
  and rscode renders through wgpu). Frame, startup and interactive timings
  therefore depend on the host GPU, drivers and Xvfb setup and are not
  hardware-normalized; treat them as comparative on this host, not as
  physical latency or software-rendering rankings.
- **Matched extensions, not identical editors.** Every editor runs its own
  workbench core with no bundled extensions; bucode, rscode and VS Code also
  load the same test extension, while Zed (no VS Code extension API) runs clean.
  bucode's core includes syntax highlighting, git SCM, the watcher, search and
  the LSP client; VS Code's core still includes Electron/Chromium, its debug
  and marketplace UI and the built-in agent host; rscode keeps two theme-only
  packages so it can open a window. Built-in extensions (language servers,
  debuggers, AI chat, git, grammars) are off everywhere. This compares the
  workbench cores plus one identical extension where supported, not full
  product scope.
- **VS Code's agent host** (`copilot-runtime` + its utility process) starts in
  1.150 even with `chat.disableAIFeatures: true`, no built-in extensions and
  `--disable-extension GitHub.copilot-chat`. It is included in the total
  memory and timing numbers and its idle PSS is reported separately
  (`agenthost_pss_mib`, `core_pss_mib`).
- **Extension host runtime (Bun).** bucode and rscode run extensions under Bun:
  bucode spawns the system `bun` on `PATH`, while rscode's release tree bundles
  its own copy. Extension-host memory and `extension_s` include whichever Bun
  each editor launches; bucode's install footprint excludes its external Bun
  (reported separately by `footprint.py`).
- **Zed profile path.** With `--user-data-dir`, Zed reads settings from
  `<user-data-dir>/config/settings.json`; the harness writes the isolated
  settings there and keeps `HOME`/XDG dirs inside the scratch directory.
- **Fresh profile, no restored session.** Profiles are created once per
  benchmark invocation and reused between the warm-up and measured rounds, so
  `bench.py` measures fresh-profile workspace startup. Saved sessions and
  restored inactive documents are not present in this scenario.
- **Deferred startup is still counted.** `ready_s` and `cpu_s` use rscode's
  CPU-settled definition after the first window. Work scheduled after the
  first paint (for example LSP, extension-host or deferred document startup)
  is still covered by `extension_s`, which waits for the test extension's
  first answer, and by the long-run idle CPU and 60-90 s memory metrics; `cpu_s`
  is CPU at the ready point, not total CPU spent during all startup work.
- **Time is noisy on a shared desktop**; memory is stable. Report the load
  with the numbers (it is in `*.meta.json` and the raw TSV).
- The workspace is rscode's repository checkout (2,783 files including
  `.git`), not the 21,627-file VS Code checkout rscode's release notes use, so absolute times
  are lower for every editor and not directly comparable to their macOS table.

## Method revisions and historical comparability

The 2026-12-27 four-way results in [RESULTS_4WAY.md](RESULTS_4WAY.md) predate
the following harness fixes. Re-run the relevant script before comparing new
numbers directly with those historical rows:

- The sampler now attaches before the app is launched; earlier runs started it
  after launch and could miss the first ~40–60 ms of CPU and memory samples.
- Quit completion is polled every 5 ms instead of ~65 ms, lowering the `quit_s`
  floor (historical ~0.07 s values reflect the old floor).
- Every editor gets an isolated `HOME`/XDG environment and cleared
  `VSCODE_*`/`ELECTRON_RUN_AS_NODE` variables; earlier rscode and VS Code runs
  inherited host caches/environment.
- `openfile.py` resets the extension marker before each run, waits with strict
  timestamp parsing, and recovers VS Code's extension-host PSS from its main
  log after quit; older openfile runs could report stale `extension_s` or an
  `exthost_pss_mib` of 0 for VS Code.
- Metadata now captures `load_before_run` before the runs (not after), includes
  every script's `seed`/`max_load`/`load_wait` and per-binary SHA-256, and is
  written atomically.


## Typing latency benchmark

```sh
python3 bench/typing.py --apps bucode,rscode,vscode,zed --runs 3 --keys 30 \
  --scenario plain --out bench/results/2026-12-27-4way-typing-plain.tsv
```

Uses the matched profiles above plus `"editor.cursorBlinking": "solid"`
(`cursor_blink: false` for Zed). Each editor opens a fresh sample file on a
private Xvfb display; after startup is ready and the extension has answered
(except Zed), the script focuses the real X11 window and injects lower-case
keys with XTEST. `min_ms`, `median_ms`, `mean_ms`, `p90_ms`, `p95_ms`, `p99_ms`,
`max_ms` and `stdev_ms` are key press to the first XDamage event for the
window; all key presses across runs are pooled in the summary. Ctrl+S is sent at
the end, the file is re-read and the run fails if the typed keys did not reach
the buffer.

Scenarios: `--scenario plain` (200-line plain text, default), `--scenario rust`
(500-line Rust), `--scenario rust-large` (~1 MiB Rust). Each scenario supports
`--warmup` and writes raw per-run rows and pooled summary to TSV plus meta.
Results are in [RESULTS_4WAY.md](RESULTS_4WAY.md); raw data in
`results/2026-12-27-4way-typing-*.tsv`.

## Scroll latency benchmark

```sh
python3 bench/scroll.py --apps bucode,rscode,vscode,zed --runs 3 --warmup 1 \
  --scrolls 30 --out bench/results/2026-12-27-4way-scroll.tsv
```

Opens the 500-line Rust file on Xvfb, waits for ready, moves the pointer into
the window and injects wheel-down notches with XTEST; each notch is timed to the
first XDamage paint. Solid caret avoids blink damage. A 2 s timeout fails the
run. Writes per-run rows and pooled percentile summary like `typing.py`.

## UI large-file opening benchmark

```sh
python3 bench/openfile.py --apps bucode,rscode,vscode,zed --runs 3 --warmup 1 \
  --scenarios rust-500,rust-1m,rust-5m \
  --out bench/results/2026-12-27-4way-openfile.tsv
```

Launches each editor directly on synthetic Rust files (~12.8 KB / 500 lines,
~1 MiB / 40,945 lines, ~5 MiB / 203,809 lines) and measures first window,
CPU-settled ready, extension first answer (VS Code-family), CPU until ready,
process-tree peak anonymous/RSS, PSS at stop, processes, threads, FDs and quit.
The summary is grouped by scenario; `graph.py --scenario <name>` renders one
scenario's medians.

## Install footprint

```sh
python3 bench/footprint.py --apps bucode,rscode,vscode,zed \
  --out bench/results/2026-12-27-4way-footprint.tsv
```

Sums logical file sizes and counts files per installation: bucode's single
executable; rscode's release directory; VS Code's `/usr/share/code`; Zed's
`/usr/lib/zed` plus its `zeditor` CLI when present. Symlinks are not followed:
symlinked files count by their link size, and symlinked directories are not
traversed.

`install_bytes` keeps its original meaning: the editor's own install tree.
bucode's extension host additionally requires an external `bun` executable on
`PATH`; `footprint.py` locates it, records its path, version, bytes and SHA-256
in the metadata, and reports `external_runtime_bytes` plus
`total_with_runtime_bytes` separately (missing Bun is shown as
`missing (needs bun)`). rscode bundles its Bun runtime inside its release tree
and VS Code includes Electron, so those are already in `install_bytes`. Compare
either `install_bytes` or `total_with_runtime_bytes` explicitly; older footprint
TSVs have only `install_bytes` and did not record the external Bun runtime.

## Interpreting typing and scroll numbers

Timing is key/wheel event to first XDamage on Xvfb, not physical
input-to-photon latency or full frame time. XDamage fires for any window
damage, including background syntax/tokenization repaints, so occasional fast
samples or a bimodal run can appear on large syntax files (use run medians and
p95/p99 rather than a pooled mean). Medians near 16.7/33.3/50 ms can reflect
Xvfb/editor frame pacing and damage scheduling (rscode ~34 ms, Zed ~50 ms in the
2026-12-27 run), not necessarily rendering cost alone. See Notes and limits for
the Xvfb/GPU-backend caveat; this is a comparative harness under private Xvfb,
not a desktop latency claim.

## Large-file benchmark

`bench/large_file.py` measures `bucode`'s rope-backed `TextDocument` (no UI) on
synthetic Rust-like files from 1 MiB to 25 MiB (or `--sizes 1,5,25,100`), with
fresh processes for peak RSS attribution:

```sh
python3 bench/large_file.py            # full matrix -> bench/RESULTS_LARGE_FILES.md
python3 bench/large_file.py --quick    # 1 MiB smoke run -> temp report
```

Current results and findings are in [RESULTS_LARGE_FILES.md](RESULTS_LARGE_FILES.md):
25 MiB (539,901 lines) opens in ~0.1 s at ~250 MB/s with ~81 MiB peak RSS; a
mid-file single-char edit costs ~0.25 ms; search, save and undo scale linearly.
It also documents the memory cost of the TextMate state cache just under the
syntax limits and the bounded syntax resync on far jumps.
