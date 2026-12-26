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
