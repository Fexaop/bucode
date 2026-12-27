# Benchmark harness

Compares **bucode**, **rscode** and **VS Code** on Linux with the whole-app
methodology from rscode's [`docs/performance.md`](https://github.com/rokartur/rscode/blob/main/docs/performance.md)
("Whole app, measured from outside"), in a matched configuration: no bundled
extensions, the same workspace and settings, and the same test extension
installed and activated in every editor.

Results for this machine and versions: [RESULTS.md](RESULTS.md).

## Files

| File | Purpose |
|---|---|
| `bench.py` | Runner: launches each editor on a private Xvfb display, measures startup, idle CPU, memory and quit, prints the median table and writes a TSV. |
| `sampler.py` | Process-tree sampler: CPU log every 50 ms, peak anonymous/RSS, per-process peaks, settled PSS/anonymous/RSS, inotify watches, extension-host and agent-host PSS. Adapted from rscode's `port/tools/perf/bench-memory.py` (Apache-2.0). |
| `window.py` | X11 probe: lists wide mapped top-level windows, waits for a new one, sends `WM_DELETE_WINDOW`. Uses a before/after diff, because BUI's X11 host does not set `_NET_WM_PID` (rscode's probe matches on that property). |
| `typing.py` | Typing-to-first-paint benchmark: real X11 window on Xvfb, XTEST key injection, XDamage timing, Ctrl+S buffer check; writes TSV/meta like `bench.py`. |
| `run.sh` | One-shot full run (builds release bucode, calls `bench.py`). |
| `large_file.py` | Large-file benchmark orchestrator: builds/runs `src/bin/largefile-bench.rs` per size and writes `RESULTS_LARGE_FILES.md`. |
| `graph.py` | Renders benchmark TSVs as dark horizontal grouped-bar SVG charts with the "Apple scale" (log-ratio: +10% = 2× bar length). |
| `largefile-bench.rs` | (in `src/bin/`) Rope-backed `TextDocument` benchmark: open, edits, undo/redo, find, save, line access, peak RSS. |
| `fixtures/extensions/bench-first-call/` | Test extension installed in all three editors: records launch to the first answer from the main thread (`extension_s`). |
| `results/` | Raw TSV (`<date>.tsv`), metadata (`<date>.meta.json`) and docs. |

Python 3 standard library only; no packages to install.

## Requirements

- Linux with `libX11.so.6`, `Xvfb` and Python 3
- A release bucode: `cargo build --release`
- rscode Linux x64 release:
  `https://github.com/rokartur/rscode/releases/download/v1.151.0.5/RSCode-1.151.0.5-linux-x64.tar.gz`
  extracted to `/tmp/rscode-release/RSCode-linux-x64/` (`RSCODE=` overrides)
- VS Code, binary at `/usr/share/code/code` (`VSCODE=` overrides; other layouts use `code`'s Electron binary)
- The folder all editors open, e.g. a shallow clone of rscode:
  `git clone --depth 1 https://github.com/rokartur/rscode /tmp/rscode-probe`

## Run

```sh
cargo build --release
python3 bench/bench.py --folder /tmp/rscode-probe --runs 6 --long-runs 3
```

Quick smoke test (about a minute; wait at least 15 s so VS Code's agent host
has started):

```sh
python3 bench/bench.py --runs 1 --long-runs 1 --warmup 0 --idle-from 15 --idle-seconds 3 --out /tmp/bench-smoke.tsv
```

Useful flags: `--apps bucode,rscode,vscode` (subset), `--warmup N`,
`--idle-from S`, `--idle-seconds S`, `--max-load L`, `--no-xvfb` (use the
current `$DISPLAY`, which opens windows on the live desktop), `--keep` (keep
per-app logs and process dumps). `BUCODE`, `RSCODE`, `VSCODE` override the
binaries. Runs use a private Xvfb display by default: real X11 windows, never
on the active desktop and never headless.

## What each editor gets

Apples to apples — each editor gets the same three things:

1. **Fresh profile.** Its own `user-data` dir for all its runs, created per
   benchmark invocation, with `User/settings.json` containing
   `{"chat.disableAIFeatures": true}`. bucode gets
   `BUCODE_CONFIG_DIR=<dir>/user-data`, so it uses the same settings and
   `<dir>/user-data/extensions` instead of `~/.config/bucode`.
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
3. **The same test extension.** `bench/fixtures/extensions/bench-first-call`
   is copied into `<dir>/user-data/extensions/` for every editor and declares
   `"activationEvents": ["*"]`. Its `activate` awaits
   `vscode.commands.getCommands(true)` and writes the timestamp to
   `$BENCH_DATA/first-call`. All three editors therefore start an extension
   host and activate the same extension at launch.

rscode and VS Code receive:

```text
--disable-workspace-trust --user-data-dir <dir>/user-data
--extensions-dir <dir>/user-data/extensions <FOLDER>
```

bucode receives only `<FOLDER>` plus `BUCODE_CONFIG_DIR` and an isolated
`HOME` under the scratch directory, so its VS Code extension discovery does
not pick up the host user's personal `~/.vscode/extensions`.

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
| `exthost_pss_mib` | PSS of extension-host processes at the end of the idle window. rscode: the `bun ... bootstrap-exthost.js` process. bucode: `bun .../exthost/<hash>/host.js`. VS Code: the pid its main log reports for the extension host, because Electron rewrites `/proc/<pid>/cmdline` on Linux. |
| `agenthost_pss_mib` | PSS of VS Code's built-in agent-host processes at the end of the idle window: the utility process VS Code prints as `[AgentHost:stderr] (node:PID)` plus any `copilot-runtime` child. 0 for bucode and rscode. |
| `core_pss_mib` | `pss_mib - agenthost_pss_mib` (derived; excludes only VS Code's AI agent host). |
| `processes` | Processes in the tree at the end of the idle window. |
| `watches` | inotify watches held by the tree (shown in the raw TSV). |

Typing-to-first-paint is measured separately by `typing.py` (see below). Not
measured: scroll/full frame times, LSP responsiveness, terminal throughput,
opening a large file, a cold file cache or long editing sessions.

## Notes and limits

- **Private Xvfb display** (`1600x1000x24`, no window manager) keeps windows
  off the live desktop and makes the window probe unambiguous: the editors
  render real X11 windows, never headless and never on the active Wayland/niri
  or X11 session. Rendering is software (no GPU acceleration), which affects
  frame cost, not the metrics above much beyond startup.
- **Matched extensions, not identical editors.** Every editor runs its own
  workbench core with no bundled extensions and the same test extension.
  bucode's core includes syntax highlighting, git SCM, the watcher, search and
  the LSP client; VS Code's core still includes Electron/Chromium, its debug
  and marketplace UI and the built-in agent host; rscode keeps two theme-only
  packages so it can open a window. Built-in extensions (language servers,
  debuggers, AI chat, git, grammars) are off everywhere. This compares the
  workbench cores plus one identical extension, not full product scope.
- **VS Code's agent host** (`copilot-runtime` + its utility process) starts in
  1.150 even with `chat.disableAIFeatures: true`, no built-in extensions and
  `--disable-extension GitHub.copilot-chat`. It is included in the total
  memory and timing numbers and its idle PSS is reported separately
  (`agenthost_pss_mib`, `core_pss_mib`).
- **Time is noisy on a shared desktop**; memory is stable. Report the load
  with the numbers (it is in `*.meta.json` and the raw TSV).
- The workspace is rscode's repository checkout (2,787 files including
  `.git`), not the 21,627-file VS Code checkout rscode's release notes use, so absolute times
  are lower for every editor and not directly comparable to their macOS table.


## Typing latency benchmark

```sh
python3 bench/typing.py --runs 3 --keys 30 --out bench/results/2026-12-25-typing.tsv
```

Uses the same matched profiles as `bench.py` (no bundled extensions, same
settings and test extension, plus `"editor.cursorBlinking": "solid"`). Each
editor opens a fresh 200-line plain-text file; after startup is ready and the
extension has answered, the script focuses the real X11 window on a private
Xvfb display and injects lower-case keys with XTEST. `median_ms`, `p95_ms` and
`max_ms` are key press to the first XDamage event for the window. Ctrl+S is
sent at the end and the file is read back to verify the typed text reached the
buffer. This measures typing-to-first-paint on software-rendered Xvfb, not
physical input latency, full frame time or scroll frames. Results are in
[RESULTS.md](RESULTS.md); raw data in `results/<date>-typing.tsv`.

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
