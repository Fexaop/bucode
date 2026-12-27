# Performance optimization results and flame graphs

**Date:** 2026-12-25 · **Host:** AMD Ryzen 7 5800HS (16 logical CPUs), 15.0 GiB RAM, Linux 7.3.8-zen1-1-zen · **Build:** release with debug symbols (`CARGO_PROFILE_RELEASE_STRIP=false CARGO_PROFILE_RELEASE_DEBUG=2`)

This pass focused on the two workloads that were visibly slow on large files:
opening/editing/searching documents, and rendering a scrolled editor frame.
Flame graphs were captured with `pprof`-style sampling of the real headless BUI
window (`scroll-bench`) and of individual document operations.

## Flame graphs

| File | What it shows |
|---|---|
| [`flamegraphs/scroll-before.svg`](flamegraphs/scroll-before.svg) | Full scroll frame, 5 MiB Rust-like file, before optimizations |
| [`flamegraphs/scroll-after.svg`](flamegraphs/scroll-after.svg) | Same scroll frame after all optimizations in this pass |
| [`flamegraphs/doc-open.svg`](flamegraphs/doc-open.svg) | `TextDocument::from_text` on 5 MiB |
| [`flamegraphs/doc-find.svg`](flamegraphs/doc-find.svg) | `find_all` over 5 MiB |
| [`flamegraphs/doc-edit.svg`](flamegraphs/doc-edit.svg) | Single-character edit at the end of 5 MiB |
| [`flamegraphs/doc-undo.svg`](flamegraphs/doc-undo.svg) | Undo of that edit |
| [`flamegraphs/doc-line.svg`](flamegraphs/doc-line.svg) | Random line access |
| [`flamegraphs/doc-highlight-cold.svg`](flamegraphs/doc-highlight-cold.svg) | Cold syntax-highlight window after jumping to line 100,000 |
| [`flamegraphs/doc-highlight-warm.svg`](flamegraphs/doc-highlight-warm.svg) | Repeated highlight of the same visible window |

The scroll profile makes the shift visible: bucode's own
`render_viewport`/`render_minimap` share dropped from ~8% of samples to ~4%,
and `render_minimap` went from hundreds of absolutely positioned bars per
frame to one canvas draw. Most of the remaining time is inside BUI's layout
and rasterization (`layout::` ~53%, `paint::` ~19%), not bucode's model.

## Scroll frame latency

Command: `scroll-bench --mb 5 --frames 1500 --json` on the generated 5 MiB
file (66,508 lines), 1,500 scroll+layout+render frames per run. Median of
five runs, baseline and optimized binaries interleaved on the same machine:

| Metric | Before | After | Improvement |
|---|---:|---:|---:|
| Average frame | 3.43 ms | 1.99 ms | **1.72×** |
| p50 | 3.29 ms | 1.94 ms | **1.70×** |
| p95 | 5.10 ms | 2.81 ms | **1.81×** |
| Max | 10.64 ms | 6.61 ms | **1.61×** |

Raw optimized run: [`results/2026-12-25-scroll-5mb-after.json`](results/2026-12-25-scroll-5mb-after.json).

## Large-file model benchmark

Command: `largefile-bench --mb 5 --json` (single fresh process per run; raw
JSON before/after is in
[`results/2026-12-25-largefile-5mb-before.json`](results/2026-12-25-largefile-5mb-before.json)
and
[`results/2026-12-25-largefile-5mb-after.json`](results/2026-12-25-largefile-5mb-after.json)).

| Metric | Before | After | Improvement |
|---|---:|---:|---:|
| Open `from_text` | 10.68 ms | 5.36 ms | **2.0×** |
| Reopen from disk | 8.47 ms | 2.73 ms | **3.1×** |
| `find_all` full scan | 2.69 ms | 1.46 ms | **1.8×** |
| Edit at end, per edit | 26.9 µs | 0.29 µs | **~94×** |
| Edit at middle, per edit | 45.4 µs | 0.98 µs | **~46×** |
| Random-middle edit, per edit | 42.3 µs | 3.58 µs | **~12×** |
| Undo at end, per undo | 26.7 µs | 0.30 µs | **~90×** |
| Line access, middle | 6.55 µs | 0.033 µs | **~200×** |
| Line access, last line | 2.14 µs | 0.011 µs | **~200×** |
| Peak RSS after open | 27.1 MiB | 16.8 MiB | **-38%** |
| Peak RSS total | 38.3 MiB | 29.6 MiB | **-23%** |
| Cold highlight window (line 100,000) | 32.7 ms | 32.1 ms | unchanged |
| Warm highlight window | 0.0049 ms | 0.0073 ms | small-cache noise |

Cold highlighting is dominated by syntect parsing; it is a one-time cost and
was left alone. Warm redraws reuse the syntax cache and cost microseconds.

## What changed

### Model (`src/model/`)

- **Rope (`rope.rs`)**: per-chunk newline-offset and ASCII caches; line lookup
  is O(log chunks) instead of scanning chunk text; edits update chunks and
  caches incrementally instead of rebuilding the whole rope; faster splitter.
- **Document (`document.rs`)**: newline normalization uses `Cow` and avoids
  copying LF files; `find_all` uses `memchr::memmem`; ASCII fast paths for
  column/display-width helpers; added `highlight_line_ref` so rendering borrows
  tokens instead of cloning them.
- **Syntax (`syntax.rs`)**: parse states are allocated lazily instead of one
  slot per line at open; far jumps use a sparse resync window; the per-line
  parse buffer is reused across lines.

### Render (`src/workbench/`)

- **Minimap**: bars are cached in `Rc<Vec<MinimapBar>>` and drawn by one
  canvas, replacing hundreds of per-frame absolutely-positioned elements.
- **Typed styles**: dynamic `format!("...px")` CSS strings in `editor.rs` were
  replaced with typed BUI style calls (`.top(px(...))`, `.left(...)`, `.w(...)`,
  `.h(...)`), avoiding per-frame CSS parsing/allocation.
- **Visible rows**: wrapped rows reuse the previous row's `Rc<String>` directly
  instead of per-frame `HashMap`s; line lengths come from the rope's cached
  `line_len` rather than counting every character; syntax tokens are borrowed.
- **Line elements**: adjacent same-color tokens merge into one run; punctuation
  and operators inherit `.code-line`'s color and become bare text children
  instead of styled elements. A typical highlighted Rust line now emits about
  five styled spans plus text runs instead of ~13 styled spans, roughly halving
  BUI element-tree/cascade work per line while preserving theme colors.

## Remaining costs

In the final scroll flame graph, bucode's render code is only ~3.5% of
samples. The rest is BUI internals:

- `layout::Builder::inline_items` / `pieces` / `cascade` / `matched_rules`:
  inline span layout and CSS selector matching for the visible rows.
- `paint::` and `BUI_raster_text_run` / `BUI_raster_fill_rect`: software text
  and rectangle rasterization (especially expensive in headless/Xvfb tests).

Further large gains would need BUI-side work (for example, a public canvas
text API that accepts a font family so bucode's monospace text could be drawn
as runs without per-token DOM elements, or fewer style passes per element).
Those would be API/engine changes rather than bucode-local fixes.

## Tests

- `cargo test --lib`: **103 passed** on a clean run. One concurrent run hit
  the pre-existing flaky `services::pty::tests::runs_command_and_streams_output`
  timing test; it passed when rerun in isolation.
- `cargo test --test workbench`: **19 passed**, 1 skipped
  (`extension_host_runs_command_edits_and_shows_status` requires `bun`, which
  is not installed in this environment).
- `cargo test --test exthost`: 3 passed, 4 failed for the same missing-`bun`
  reason; no extension-host code was changed in this pass.

## Reproduce

```sh
cargo build --release --bin scroll-bench --bin largefile-bench
./target/release/scroll-bench --mb 5 --frames 1500 --json
./target/release/largefile-bench --mb 5 --json
```

Flame graphs were generated from the same binaries built with debug symbols
using a small external `pprof` harness; the SVG files above are self-contained.

---

# Follow-up optimization pass (2026-12-27)

**Host:** Intel Core Ultra 7 258V (8 cores), 30.8 GiB RAM, Linux
7.3.8-1-cachyos, Xvfb 1600×1000×24 for whole-app runs; microbenchmarks ran
locally against the pre-pass baseline captured on the same machine.

## Whole-app benchmark

Raw data:
[`results/2026-12-27-bucode-rscode-vscode.tsv`](results/2026-12-27-bucode-rscode-vscode.tsv)
and
[`results/2026-12-27-bucode-rscode-vscode.meta.json`](results/2026-12-27-bucode-rscode-vscode.meta.json).
The harness now isolates `HOME` for bucode (as it already did for the other
editors' extension directories), so the matched no-bundled-extensions profile
does not scan the host user's personal `~/.vscode/extensions`.

| Metric | bucode | rscode | VS Code |
|---|---:|---:|---:|
| First window (s) | **0.03** | 0.18 | 0.27 |
| Ready (s) | **0.08** | 0.52 | 3.78 |
| Extension first answer (s) | **0.04** | 0.35 | 1.03 |
| CPU until ready (s) | **0.11** | 0.52 | 3.94 |
| Quit (s) | 0.06 | 0.06 | 0.84 |
| Idle CPU (% of a core) | **0.0** | 0.8 | 0.4 |
| Peak anonymous memory (MiB) | **23** | 150 | 830 |
| Peak RSS (MiB) | **65** | 444 | 2,057 |
| PSS at idle (MiB) | **50** | 300 | 766 |
| PSS excluding VS Code agent host (MiB) | **50** | 300 | 552 |
| Extension host PSS (MiB) | **23** | 75 | 53 |
| Processes at idle | **2** | **2** | 12 |

## Microbenchmarks

Baseline was measured before this pass on the same machine:

| Workload | Before | After | Improvement |
|---|---:|---:|---:|
| Typing, 70 KiB Rust file, average | 121.44 ms | 3.3–3.6 ms | **~35×** |
| Typing, 70 KiB Rust file, p50 | 120.98 ms | 2.9–3.2 ms | **~40×** |
| Scroll frame, 5 MiB / 66,508 lines, p50 | 3.04 ms | 2.25–2.39 ms | **~1.3×** |
| Scroll frame p95 | 4.74 ms | 3.30–3.48 ms | **~1.4×** |
| Rope edit at end, per edit | 1.32 µs | 0.30 µs | **~4.4×** |
| Rope edit at middle, per edit | 0.88 µs | 0.37 µs | **~2.4×** |
| Rope edit random middle, per edit | 4.52 µs | 3.75 µs | **~1.2×** |
| Undo random middle | 1.23 µs | 0.52 µs | **~2.4×** |
| `find_all` 5 MiB full scan | 1.97 ms | 1.60 ms | **~1.2×** |
| Case-insensitive `find_all` (5 MiB) | new fast path | 1.46 ms | — |
| Cold highlight window (131 lines) | 37.8 ms | 33.1 ms | **~1.1×** |
| Warm highlight window | 0.0055 ms | 0.0041 ms | **~1.3×** |
| Reopen from disk (5 MiB) | 3.33 ms | 2.61 ms | **~1.3×** |

Typing latency is now flat with file size on the benchmark file (70 KiB,
1 MiB, 2 MiB all ~3.1–3.6 ms per keystroke) because fold detection is reused
for structure-neutral edits and the minimap no longer thrashes the TextMate
parser.

## What changed

### Interaction and rendering

- **Minimap:** replaced 266 random full-TextMate lookups per edit with a
  bounded 88-column lightweight lexer; the old path cleared/resynced the
  syntax parser thousands of lines per keystroke.
- **Syntax highlighter:** single-line edits keep old parse states/token cache
  as reuse candidates and converge back to them in O(1) when the grammar state
  is unchanged; scopes are classified in one reverse pass.
- **Fold/wrap layout:** byte-based fold detection, O(n) Python/YAML indentation
  detection, no full `WrapLayout` rebuild while folds are inactive, binary
  search for fold chevrons, and fold-range reuse when edits cannot change brace
  or indentation structure.
- **Editor caches:** find matches cached by `(version, query, case)`, bracket
  pairs cached by `(version, cursor)`, enclosing-symbol breadcrumb lookup
  cached/incrementally validated, duplicate rope line-length lookups removed,
  and canonicalizing syscalls removed from the per-frame path.
- **Themes/styles:** theme CSS parsed once into shared BUI `Decl`s; dynamic
  `format!("...px")` CSS replaced with typed geometry methods; icon theme
  lookups borrow instead of cloning definitions.
- **Terminal:** rows rendered by borrowing instead of cloning screen rows,
  style signatures compared structurally with CSS/value strings allocated only
  per run, colors passed as `Rgba`, and PTY feeds parsed without a redundant
  byte-buffer copy.
- **Sidebar/explorer:** flattened tree rows cached with `Rc` invalidation;
  search result rendering no longer clones the result list every frame;
  extensions list/marketplace rendering avoids cloning all extension records.

### Models and services

- **Fuzzy/Quick Open:** reusable `FuzzyMatcher` with ASCII byte fast path,
  O(n·m) scoring (12-char recent window + saturated prefix bucket), score-only
  pass for all files and positions/labels materialized only for the top 200.
  Command palette modes reuse one matcher per query.
- **Workspace index/search:** no per-entry relative-path allocations when
  excludes are empty, cached file index reused for live search instead of
  re-walking the tree per keystroke, ASCII `memchr` case-insensitive search,
  and exact allocation sizing for index collections.
- **Rope/document:** single-chunk edits update prefix tables by suffix delta,
  local-only normalization scans, exact-capacity newline tables, `memchr` line
  iteration, ASCII fast paths for `type_char`/Backspace pair checks, and a
  case-insensitive `find_all` fast path.
- **Extension host:** incremental `didChangeIncremental` patch messages with
  UTF-16 ranges (no full-document text over the pipe per keystroke), active
  editor snapshots only on path change, lazy `TextDocument` line tables in the
  shim, and direct cache-map lookup.
- **Git:** `query_status` uses one `git status --branch -z` process for
  branch/upstream/ahead-behind/changes instead of five separate git processes.
- **LSP/exthost sync:** document changes are shared across LSP and extension
  host consumers before clearing once at the end of the frame; diagnostics
  lookup tries the direct path before canonicalizing.

## Verification

- `cargo test`: **125 lib tests, 11 exthost tests, 1 exthost_debug test, 45
  workbench tests passed** (includes a new incremental didChange host test).
- `scroll-bench --mb 5 --frames 1500 --json` (5 runs): median p50 **2.25 ms**,
  p95 **3.30 ms**.
- `typing-probe 70` (3 runs): median p50 **2.88–2.91 ms**, p95 **3.98–4.03 ms**.
- `largefile-bench --mb 5 --json` (3 runs): values in the table above.
