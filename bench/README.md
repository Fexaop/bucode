# Benchmark harness

Compares **bucode**, **rscode** and **VS Code** on Linux with the whole-app
methodology from rscode's [`docs/performance.md`](https://github.com/rokartur/rscode/blob/main/docs/performance.md)
("Whole app, measured from outside") and the same Linux launch flags as
rscode's own benchmark runner.

Results for this machine and versions: [RESULTS.md](RESULTS.md).

## Files

| File | Purpose |
|---|---|
| `bench.py` | Runner: launches each editor on a private Xvfb display, measures startup, idle CPU, memory and quit, prints the median table and writes a TSV. |
| `sampler.py` | Process-tree sampler: CPU log every 50 ms, peak anonymous/RSS, per-process peaks, settled PSS/anonymous/RSS, inotify watches, extension-host PSS. Adapted from rscode's `port/tools/perf/bench-memory.py` (Apache-2.0). |
| `window.py` | X11 probe: lists wide mapped top-level windows, waits for a new one, sends `WM_DELETE_WINDOW`. Uses a before/after diff, because BUI's X11 host does not set `_NET_WM_PID` (rscode's probe matches on that property). |
| `run.sh` | One-shot full run (builds release bucode, calls `bench.py`). |
| `large_file.py` | Large-file benchmark orchestrator: builds/runs `src/bin/largefile-bench.rs` per size and writes `RESULTS_LARGE_FILES.md`. |
| `largefile-bench.rs` | (in `src/bin/`) Rope-backed `TextDocument` benchmark: open, edits, undo/redo, find, save, line access, peak RSS. |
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

Quick smoke test (about a minute):

```sh
python3 bench/bench.py --runs 1 --long-runs 1 --warmup 0 --idle-from 5 --idle-seconds 2 --out /tmp/bench-smoke.tsv
```

Useful flags: `--apps bucode,rscode,vscode` (subset), `--warmup N`,
`--idle-from S`, `--idle-seconds S`, `--max-load L`, `--no-xvfb` (use the
current `$DISPLAY`), `--keep` (keep per-app logs and process dumps).
`BUCODE`, `RSCODE`, `VSCODE` override the binaries.

## What each editor gets

Each editor has its own `user-data` dir and an empty `extensions` dir for all
its runs, created fresh per benchmark invocation. `User/settings.json` gets
`{"chat.disableAIFeatures": true}`. rscode and VS Code receive:

```text
--disable-workspace-trust --user-data-dir <dir>/user-data
--extensions-dir <dir>/extensions <FOLDER>
```

VS Code additionally gets `--no-sandbox --disable-dev-shm-usage
--disable-extension GitHub.copilot-chat`, the flags rscode's documentation
uses for its Linux run. bucode receives only `<FOLDER>`.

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
| `cpu_s` | CPU time of the process tree at ready, including exited children (`utime + stime + cutime + cstime`). |
| `idle_pct` | CPU of the tree between `idle_from` and `idle_from + idle_seconds` after launch, as % of one core. |
| `quit_s` | `WM_DELETE_WINDOW` to the window until every tracked process of the tree is gone. |
| `peak_anonymous_mib`, `peak_rss_mib` | Largest sampled sum of `RssAnon` / `VmRSS` over the tree during the long run. |
| `process_peaks_rss_mib` | Sum over processes of each process's own `VmHWM`. |
| `pss_mib`, `anonymous_mib`, `rss_mib` | Settled sums from `smaps_rollup` / `status` at the end of the idle window. PSS divides shared pages among their users (Linux's equivalent of footprint). |
| `exthost_pss_mib` | PSS of extension-host processes at the end of the idle window. rscode: the `bun ... bootstrap-exthost.js` process. VS Code: the pid its main log reports for the extension host, because Electron rewrites `/proc/<pid>/cmdline` on Linux. |
| `processes` | Processes in the tree at the end of the idle window. |
| `watches` | inotify watches held by the tree (shown in the raw TSV). |

Not measured here: extension activation latency (rscode's `extension_s`),
frame times / input latency, opening a large file, or a cold file cache.

## Notes and limits

- **Private Xvfb display** (`1600x1000x24`, no window manager) keeps windows
  off the live desktop and makes the window probe unambiguous. Rendering is
  software (no GPU acceleration), which affects frame cost, not the metrics
  above much beyond startup.
- **Scope differs.** bucode is a workbench and editor core; rscode and VS Code
  run an extension host and language services. The comparison shows the cost
  of that scope, not two apps doing the same work.
- **Time is noisy on a shared desktop**; memory is stable. Report the load
  with the numbers (it is in `*.meta.json` and the raw TSV).
- The workspace is rscode's repository checkout (2,778 files including
  `.git`), not the 21,627-file VS Code checkout rscode's release notes use, so absolute times
  are lower for every editor and not directly comparable to their macOS table.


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
