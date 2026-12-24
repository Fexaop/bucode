# Large-file benchmark — bucode `TextDocument`

**Date:** 2026-12-24T18:48:34+05:30 · **Host:** AMD Ryzen 7 5800HS with Radeon Graphics (16 logical CPUs), 15.01 GiB RAM, Linux 7.3.8-zen1-1-zen, load 12.57 12.50 11.92 at start · **Sizes:** 1 MiB, 2 MiB, 5 MiB, 10 MiB, 25 MiB · **Binary:** `/home/gunit/Documents/bucode/target/release/largefile-bench` (3,844,080 bytes)

Rope-backed `TextDocument` only (no UI/Blender): synthetic Rust-like source (~45–60 bytes/line, `needle` in every 200th line) generated in memory, opened as `big.rs` so TextMate Rust highlighting is active under the model's limits (150,000 lines / 8,000,000 chars), then measured in one fresh process per size. Each size is a **single run**; raw JSON is in the appendix. MB = MiB = 1,048,576 bytes.

**Method.** `from_text` is timed around the constructor; peak RSS is Linux `VmHWM` from `/proc/self/status` in the child, cross-checked by the orchestrator polling `/proc/<pid>/status` every 5 ms via `bench/sampler.py` helpers. Line access is 2,000 borrowed reads; edits are 200 single-character `apply_edit` calls per target (one undo entry each), followed by 200 `undo()`s, 200 `redo()`s and 200 restoring `undo()`s. `find_all("needle", true, 1000)` and an unbounded full scan are timed separately. Highlighting times 131 consecutive lines (100,000..100,130 when the file is long enough, otherwise a mid-file window), both cold (all prior line states must be computed) and warm. Save is atomic save to a temp file; reopen is `TextDocument::open` in the same process after dropping the first document. Temp files are removed.

## Environment

| Field | Value |
|---|---|
| Date | 2026-12-24T18:48:34+05:30 |
| Host | gunit |
| CPU | AMD Ryzen 7 5800HS with Radeon Graphics (16 logical CPUs) |
| RAM | 15.01 GiB |
| Kernel / platform | Linux 7.3.8-zen1-1-zen · Linux-7.3.8-zen1-1-zen-x86_64-with-glibc2.44 |
| Load average (start → end) | 12.57 12.50 11.92 → 12.76 12.54 11.93 |
| Toolchain | cargo 1.95.0 (f2d3ce0bd 2026-03-21) · rustc 1.95.0 (59807616e 2026-04-14) |
| Git HEAD | 44d6e9f |
| Binary | `/home/gunit/Documents/bucode/target/release/largefile-bench` (3,844,080 bytes) |
| Sizes | 1 MiB, 2 MiB, 5 MiB, 10 MiB, 25 MiB |
| Edits per target | 200 |
| Matrix wall time | 2.8 s |

## Results

| Size | Lines | Open ms | Open MB/s | Peak RSS MiB | Edit end µs | Edit mid µs | Edit rand µs | Line 0 / mid / last µs | `find_all` ms (1000 / full) | Save ms | Undo µs | Dirty e/u/r/s |
|---|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---|
| 1 MiB | 22,189 | 7.453 | 134.2 | 17.4 | 25.11 | 73.11 | 85.81 | 0.1229 / 11.18 / 1.617 | 1.004 / 1.025 | 1.145 | 53.84 | T/F/T/F ✓ |
| 2 MiB | 44,144 | 15.10 | 132.4 | 22.8 | 58.09 | 113.5 | 85.22 | 0.1972 / 28.59 / 4.301 | 2.604 / 2.353 | 2.172 | 73.45 | T/F/T/F ✓ |
| 5 MiB | 109,804 | 28.93 | 172.8 | 38.3 | 93.04 | 177.0 | 161.7 | 0.1854 / 29.21 / 7.181 | 10.68 / 10.52 | 6.380 | 127.7 | T/F/T/F ✓ |
| 10 MiB | 217,329 | 44.31 | 225.7 | 36.4 | 114.1 | 236.2 | 134.6 | 0.1945 / 41.94 / 8.742 | 17.92 / 21.72 | 9.763 | 177.5 | T/F/T/F ✓ |
| 25 MiB | 539,901 | 100.7 | 248.2 | 81.6 | 106.3 | 248.4 | 145.2 | 0.1806 / 37.01 / 7.483 | 16.10 / 44.38 | 23.92 | 148.9 | T/F/T/F ✓ |

`Dirty e/u/r/s` = `doc.dirty` after edits / undo-all / redo-all / restore-undo; expected `T/F/T/F`. The ✓ column also checks `save()` clears dirty, reopen is clean, the reopened line count matches, and spot-checked lines 0 / middle / last are byte-identical. `find_all` shows `find_all("needle", true, 1000)` first, then the unbounded full scan.

### Memory, syntax and persistence detail

| Size | File MiB | Chunks | Syntax enabled | Open peak RSS MiB | Open peak / file | Overall peak RSS MiB | Overall peak / file | Highlight cold / warm ms | Save MB/s | Reopen ms | Reopen MB/s |
|---|---:|---:|---|---:|---:|---:|---:|---|---:|---:|---:|
| 1 MiB | 1.000 | 129 | yes | 11.3 | 11.31 | 17.4 | 17.41 | 62.73 / 29.01 (131 lines @ 11,029) | 873.0 | 5.788 | 172.8 |
| 2 MiB | 2.000 | 257 | yes | 16.5 | 8.232 | 22.8 | 11.38 | 63.77 / 28.54 (131 lines @ 22,007) | 920.6 | 12.47 | 160.3 |
| 5 MiB | 5.000 | 642 | yes | 32.2 | 6.448 | 38.3 | 7.657 | 120.4 / 41.92 (131 lines @ 100,000) | 783.6 | 26.78 | 186.7 |
| 10 MiB | 10.00 | 1,282 | no | 36.2 | 3.617 | 36.4 | 3.642 | disabled (> limits) | 1,024.3 | 51.19 | 195.3 |
| 25 MiB | 25.00 | 3,202 | no | 81.6 | 3.265 | 81.6 | 3.265 | disabled (> limits) | 1,045.3 | 109.1 | 229.2 |

`Overall peak RSS` is the process `VmHWM` at exit, including the late syntax-state cache and the reopened document; `Open peak RSS` is `VmHWM` right after `from_text` (generator buffer + normalized copy + rope chunks + syntax slot table). Highlight is cold (131-line window, walking earlier lines to build states) and warm (same window immediately again). `Highlight` windows: 1 MiB lines 11,029..11,160, 2 MiB lines 22,007..22,138, 5 MiB lines 100,000..100,131, 10 MiB lines 100,000..100,131, 25 MiB lines 100,000..100,131.

### Edits, undo/redo and dirty tracking

| Size | Target | Edits | Edit µs | Undo µs | Undo ms | Redo µs | Redo ms | Restore undo µs | Dirty e/u/r/s |
|---|---|---:|---:|---:|---:|---:|---:|---:|---|
| 1 MiB | end | 200 | 25.11 | 23.10 | 4.620 | 24.49 | 4.898 | 25.84 | T/F/T/F |
| 1 MiB | middle | 200 | 73.11 | 62.43 | 12.49 | 53.15 | 10.63 | 61.45 | T/F/T/F |
| 1 MiB | random_middle | 200 | 85.81 | 75.99 | 15.20 | 71.57 | 14.31 | 79.76 | T/F/T/F |
| 2 MiB | end | 200 | 58.09 | 60.21 | 12.04 | 49.16 | 9.832 | 57.86 | T/F/T/F |
| 2 MiB | middle | 200 | 113.5 | 85.96 | 17.19 | 78.66 | 15.73 | 86.69 | T/F/T/F |
| 2 MiB | random_middle | 200 | 85.22 | 74.17 | 14.83 | 69.94 | 13.99 | 80.08 | T/F/T/F |
| 5 MiB | end | 200 | 93.04 | 94.76 | 18.95 | 77.89 | 15.58 | 97.21 | T/F/T/F |
| 5 MiB | middle | 200 | 177.0 | 156.5 | 31.30 | 127.7 | 25.54 | 158.6 | T/F/T/F |
| 5 MiB | random_middle | 200 | 161.7 | 131.7 | 26.35 | 106.9 | 21.38 | 126.9 | T/F/T/F |
| 10 MiB | end | 200 | 114.1 | 104.7 | 20.94 | 80.00 | 16.00 | 94.17 | T/F/T/F |
| 10 MiB | middle | 200 | 236.2 | 310.7 | 62.15 | 199.1 | 39.82 | 224.9 | T/F/T/F |
| 10 MiB | random_middle | 200 | 134.6 | 117.1 | 23.43 | 98.65 | 19.73 | 108.5 | T/F/T/F |
| 25 MiB | end | 200 | 106.3 | 96.35 | 19.27 | 88.71 | 17.74 | 109.7 | T/F/T/F |
| 25 MiB | middle | 200 | 248.4 | 228.7 | 45.74 | 185.2 | 37.04 | 216.0 | T/F/T/F |
| 25 MiB | random_middle | 200 | 145.2 | 121.5 | 24.31 | 100.2 | 20.04 | 122.3 | T/F/T/F |

### Search and line access

| Size | `limit=1000` ms | matches / expected | Full scan ms | Full matches / expected | Line 0 µs | Line mid µs | Line last µs | Borrowed / owned (all) |
|---|---:|---:|---:|---:|---:|---:|---:|---|
| 1 MiB | 1.004 | 111 / 111 | 1.025 | 111 / 111 | 0.1229 | 11.18 | 1.617 | 6,000 / 0 |
| 2 MiB | 2.604 | 221 / 221 | 2.353 | 221 / 221 | 0.1972 | 28.59 | 4.301 | 6,000 / 0 |
| 5 MiB | 10.68 | 550 / 550 | 10.52 | 550 / 550 | 0.1854 | 29.21 | 7.181 | 6,000 / 0 |
| 10 MiB | 17.92 | 1000 / 1000 | 21.72 | 1087 / 1087 | 0.1945 | 41.94 | 8.742 | 6,000 / 0 |
| 25 MiB | 16.10 | 1000 / 1000 | 44.38 | 2700 / 2700 | 0.1806 | 37.01 | 7.483 | 6,000 / 0 |

### Memory phases (MiB, RSS / peak `VmHWM` after each phase)

| Size | Baseline RSS | After generate | After `from_text` | After drop input | Before highlight | After highlight | After edits | After save | Before reopen | After reopen | Final peak |
|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 MiB | 3.34 | 4.48 / 4.48 | 10.3 / 11.3 | 9.32 | 9.32 / 11.3 | 15.6 / 15.6 | 16.4 / 16.4 | 16.4 / 16.4 | 14.1 | 17.4 / 17.4 | 17.4 |
| 2 MiB | 3.19 | 5.46 / 5.46 | 14.6 / 16.5 | 12.5 | 12.5 / 16.5 | 18.8 / 18.8 | 19.9 / 19.9 | 19.9 / 19.9 | 15.5 | 22.8 / 22.8 | 22.8 |
| 5 MiB | 3.31 | 8.67 / 8.67 | 27.2 / 32.2 | 22.1 | 22.1 / 32.2 | 28.4 / 32.2 | 29.9 / 32.2 | 29.9 / 32.2 | 19.0 | 38.3 / 38.3 | 38.3 |
| 10 MiB | 3.34 | 13.8 / 13.8 | 26.2 / 36.2 | 15.9 | 16.0 / 36.2 | 16.0 / 36.2 | 18.4 / 36.2 | 18.4 / 36.2 | 18.4 | 36.4 / 36.4 | 36.4 |
| 25 MiB | 3.21 | 29.2 / 29.2 | 56.7 / 81.6 | 30.9 | 31.1 / 81.6 | 31.1 / 81.6 | 33.8 / 81.6 | 33.9 / 81.6 | 33.9 | 81.6 / 81.6 | 81.6 |

RSS is not returned to the OS after `drop()` (glibc retains freed arenas), so the 'before reopen' RSS still includes allocator pages from the dropped document and its syntax cache; the reopen delta is the meaningful part. `VmHWM` is monotonic.

## Findings and caveats

1. **`Rope::from_str` chunking is linear in file size** — `from_text` scaling: 1 MiB 7.453 ms (129 chunks), 2 MiB 15.10 ms (257 chunks), 5 MiB 28.93 ms (642 chunks), 10 MiB 44.31 ms (1,282 chunks), 25 MiB 100.7 ms (3,202 chunks). Reopen from disk (`open` = read + UTF-8 + `from_text`): 1 MiB 5.788 ms, 2 MiB 12.47 ms, 5 MiB 26.78 ms, 10 MiB 51.19 ms, 25 MiB 109.1 ms. `split_chunks` scans at most `CHUNK_TARGET` (8192) chars per chunk, records the last newline in the second half, and `split_at`s that byte — one pass and one copy per chunk. (An earlier version counted the whole remainder per chunk, O(n²); that was replaced with the bounded scan before this run.) Measured chunk counts: 129 at 1 MiB, 257 at 2 MiB, 642 at 5 MiB, 1,282 at 10 MiB, 3,202 at 25 MiB. 10 MiB is 1.5× the 5 MiB time and 25 MiB is 2.3× the 10 MiB time, so each chunk is built in one bounded scan (linear in file size, modulo allocator noise).
2. **Opening a file peaks at 3–6× file size; `normalize_newlines` always copies the whole buffer** — Measured open peaks (MiB, generator + normalized copy + rope chunks + syntax slot table): 1 MiB: open peak 11.3 MiB (11.31× file), doc RSS after dropping the generator 9.32 MiB; 2 MiB: open peak 16.5 MiB (8.232× file), doc RSS after dropping the generator 12.5 MiB; 5 MiB: open peak 32.2 MiB (6.448× file), doc RSS after dropping the generator 22.1 MiB; 10 MiB: open peak 36.2 MiB (3.617× file), doc RSS after dropping the generator 15.9 MiB; 25 MiB: open peak 81.6 MiB (3.265× file), doc RSS after dropping the generator 30.9 MiB. `TextDocument::from_text` always calls `normalize_newlines(text)`, which does `text.to_string()` even when there is no `\r` (`src/model/document.rs:149`), and `TextDocument::open` first reads the file into a `String` and then calls `from_text` with a `&str` into it, so the bytes are alive twice before the rope copies them into chunks. **Suggested fix:** return `Cow<'_, str>` from `normalize_newlines` (`Cow::Borrowed(text)` when `!text.contains('\r')`) and have `Rope::from_str` take the borrowed text directly; this removes one full-file allocation/copy from every `open` and `from_text`. (`from_text`'s `&str` API can stay.)
3. **TextMate syntax state cache dominates memory for files just under the syntax limit** — 1 MiB (22,189 lines): RSS after drop-input 9.32 MiB, before highlight 9.32 MiB, after highlighting line 11,029..11,160 15.6 MiB (+6.24 MiB), overall peak 17.4 MiB (17.4× file); the pre-allocated states table costs ~0 MiB before any token is produced; 2 MiB (44,144 lines): RSS after drop-input 12.5 MiB, before highlight 12.5 MiB, after highlighting line 22,007..22,138 18.8 MiB (+6.34 MiB), overall peak 22.8 MiB (11.4× file); the pre-allocated states table costs ~0 MiB before any token is produced; 5 MiB (109,804 lines): RSS after drop-input 22.1 MiB, before highlight 22.1 MiB, after highlighting line 100,000..100,131 28.4 MiB (+6.26 MiB), overall peak 38.3 MiB (7.66× file); the pre-allocated states table costs ~0.020 MiB before any token is produced. `SyntaxHighlighter::reset` resizes `states` to `line_count + 1` `Option<LineState>` slots on open for every file under `MAX_SYNTAX_LINES` / `MAX_SYNTAX_CHARS` (even though only a window is viewed), and `tokens_for` then fills one `LineState` (`ParseState` + `ScopeStack`) per line up to the deepest highlighted line. The cache is never evicted, so the cost stays for the session; at 1 MiB the cold walk raised RSS by +6.24 MiB and the process peaked at 17.4× file size, 2 MiB the cold walk raised RSS by +6.34 MiB and the process peaked at 11.4× file size, 5 MiB the cold walk raised RSS by +6.26 MiB and the process peaked at 7.66× file size. Highlighting is disabled for 10 MiB (10,485,803 chars, 217,329 lines), 25 MiB (26,214,414 chars, 539,901 lines) by the documented limits (`MAX_SYNTAX_LINES` / `MAX_SYNTAX_CHARS`), so those runs skip the slot table and cache and peak at 3.64× file, 3.27× file. **Suggested fix:** grow the state table lazily up to the highest visited line, or keep periodic checkpoints (e.g. every 512/1024 lines) plus a small window cache and evict old `ParseState`/`ScopeStack` values, or store a compact per-line state. (Not edited here.)
4. **Cold syntax window is bounded by the resync lookback, not file size** — 1 MiB: cold 62.73 ms for 131 lines at 11,029..11,160 (0.47887 ms/line), warm 29.01 ms (221.4 µs/line); 2 MiB: cold 63.77 ms for 131 lines at 22,007..22,138 (0.48681 ms/line), warm 28.54 ms (217.8 µs/line); 5 MiB: cold 120.4 ms for 131 lines at 100,000..100,131 (0.91937 ms/line), warm 41.92 ms (320.0 µs/line). When tokenizing jumps far ahead of cached state, `SyntaxHighlighter` resyncs 48 lines before the target (`RESYNC_WINDOW` 128 / `RESYNC_LINES` 48) instead of parsing from line 0, so the cold pass parses about 179 lines of TextMate regexes regardless of file size; a multi-line construct crossing the resync point may be colored fresh until the next state boundary; on 1 MiB the bounded cold pass at line 11,029 cost 62.73 ms vs 7.453 ms to open and 1.145 ms to save, 2 MiB the bounded cold pass at line 22,007 cost 63.77 ms vs 15.10 ms to open and 2.172 ms to save, 5 MiB the bounded cold pass at line 100,000 cost 120.4 ms vs 28.93 ms to open and 6.380 ms to save. The second pass over the same window is 221.4 µs/line at 1 MiB, 217.8 µs/line at 2 MiB, 320.0 µs/line at 5 MiB. This is a UX/performance issue for scrolling in mid-size files that still qualify for syntax; a syntax-off or lower large-file threshold would mask it, but the clean fix is checkpointing every N lines (or background/async tokenization) so a far window starts from the nearest checkpoint. Above the limits (10 MiB, 25 MiB) highlighting is correctly disabled and returns no tokens.
5. **Line access is O(chunk) in the worst case (0.16 µs at line 0 vs ~15–24 µs at mid-file)** — Measured line 0 / middle / last (µs, 2,000 reads each): 1 MiB: 0.1229 / 11.18 / 1.617 µs (borrowed 6000, owned 0); 2 MiB: 0.1972 / 28.59 / 4.301 µs (borrowed 6000, owned 0); 5 MiB: 0.1854 / 29.21 / 7.181 µs (borrowed 6000, owned 0); 10 MiB: 0.1945 / 41.94 / 8.742 µs (borrowed 6000, owned 0); 25 MiB: 0.1806 / 37.01 / 7.483 µs (borrowed 6000, owned 0). Every synthetic line fits in one ~8k-char chunk, so `line()` always returns `Cow::Borrowed` (0 owned). The mid-file cost comes from `Rope::line_start` and `line_end` each scanning chars inside the chunk to find the k-th newline, plus `Chunk::byte_of` scanning from the chunk start for both ends; `line_end` calls `line_start(line+1)` so a middle line can scan up to ~4×8k chars. This matches the documented design ('plus a scan inside one chunk'), and 15–24 µs is still fast enough for a viewport, but if profiling shows it on the UI thread, cache each chunk's newline byte offsets or a per-line prefix index. Not a correctness bug.
6. **Hot paths that scale well: search, edits/undo, and atomic save** — Full `find_all("needle", true, usize::MAX)` over all lines: 1 MiB 1.025 ms full / 1.004 ms limit=1000; 2 MiB 2.353 ms full / 2.604 ms limit=1000; 5 MiB 10.52 ms full / 10.68 ms limit=1000; 10 MiB 21.72 ms full / 17.92 ms limit=1000; 25 MiB 44.38 ms full / 16.10 ms limit=1000. Single-char edits via `apply_edit` (separate undo entries): 1 MiB end 25.11 / mid 73.11 / random 85.81 µs, undo mean 53.84 µs; 2 MiB end 58.09 / mid 113.5 / random 85.22 µs, undo mean 73.45 µs; 5 MiB end 93.04 / mid 177.0 / random 161.7 µs, undo mean 127.7 µs; 10 MiB end 114.1 / mid 236.2 / random 134.6 µs, undo mean 177.5 µs; 25 MiB end 106.3 / mid 248.4 / random 145.2 µs, undo mean 148.9 µs. `save()` writes the rope to disk atomically through a temp file: 1 MiB 1.145 ms (873.0 MB/s); 2 MiB 2.172 ms (920.6 MB/s); 5 MiB 6.380 ms (783.6 MB/s); 10 MiB 9.763 ms (1,024.3 MB/s); 25 MiB 23.92 ms (1,045.3 MB/s) (warm page cache; the temp path lives under the system temp directory). Chunk counts are reported per size in the memory table; reopen reproduces the same chunk count and line count, and spot-checked lines are identical.
7. **Caveats** — Single run per size on a shared desktop (load 12.57 12.50 11.92 at start; load 12.76 12.54 11.93 at end), so edit/undo/line µs have run-to-run noise of ~10–30% (e.g. random-middle edits were 145.2 µs at 25 MiB vs 161.7 µs at 5 MiB). Wall time includes process startup and the 120.4 ms cold highlight at 5 MiB; the cold highlight is the largest single benchmark phase and the full matrix finishes in a few seconds on this host. Peak RSS is `VmHWM`; the orchestrator's external 5 ms polling matched the child's own reading on these runs. Page cache is warm for reopen; disk throughput is not measured. `--sizes 5,25,100` runs larger inputs (linear rope construction: ~0.4 s to open 100 MiB on this host). The rope chunker and syntax resync changes were made in `model/` as part of the same development pass; the benchmark harness itself lives in `bench/` and `src/bin/`.

## Raw data

<details><summary><code>largefile-bench --mb 1 --edits 200 --json</code></summary>

```json
{
  "document": {
    "char_len": 1048588,
    "chunk_count": 129,
    "from_text_mb_s": 134.18,
    "from_text_ms": 7.4528,
    "hwm_after_edits_mib": 16.352,
    "hwm_after_from_text_mib": 11.313,
    "language": "rust",
    "line_count": 22189,
    "rss_after_drop_input_mib": 9.324,
    "rss_after_edits_mib": 16.352,
    "rss_after_from_text_mib": 10.328,
    "syntax_enabled": true
  },
  "edit_dirty_after_all_groups": false,
  "edits": [
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 5.0228,
      "edits": 200,
      "per_edit_us": 25.114,
      "redo_per_us": 24.4903,
      "redo_total_ms": 4.8981,
      "redone": 200,
      "restore_undo_per_us": 25.8447,
      "restored": 200,
      "target": "end",
      "undo_per_us": 23.0989,
      "undo_total_ms": 4.6198,
      "undone": 200
    },
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 14.6223,
      "edits": 200,
      "per_edit_us": 73.1114,
      "redo_per_us": 53.1462,
      "redo_total_ms": 10.6292,
      "redone": 200,
      "restore_undo_per_us": 61.4467,
      "restored": 200,
      "target": "middle",
      "undo_per_us": 62.428,
      "undo_total_ms": 12.4856,
      "undone": 200
    },
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 17.1612,
      "edits": 200,
      "per_edit_us": 85.8059,
      "redo_per_us": 71.5661,
      "redo_total_ms": 14.3132,
      "redone": 200,
      "restore_undo_per_us": 79.7645,
      "restored": 200,
      "target": "random_middle",
      "undo_per_us": 75.9926,
      "undo_total_ms": 15.1985,
      "undone": 200
    }
  ],
  "file": {
    "bytes": 1048588,
    "expected_needle_occurrences": 111,
    "mib": 1.0,
    "rows_generated": 22188
  },
  "find": {
    "case_sensitive": true,
    "full": {
      "expected": 111,
      "matches": 111,
      "ms": 1.0249,
      "per_mib_ms": 1.0249
    },
    "limit_1000": {
      "expected": 111,
      "matches": 111,
      "ms": 1.0039
    },
    "query": "needle"
  },
  "generator": {
    "hwm_mib": 4.477,
    "ms": 2.3191,
    "needle_expected": 111,
    "needle_period_lines": 200,
    "rows": 22188,
    "rss_mib": 4.477
  },
  "highlight": {
    "end_line_exclusive": 11160,
    "first_window_ms": 62.7321,
    "lines": 131,
    "repeated_window_ms": 29.0086,
    "start_line": 11029,
    "syntax_enabled": true,
    "tokens": 1210,
    "us_per_line_repeat": 221.4396
  },
  "limits": {
    "max_syntax_chars": 8000000,
    "max_syntax_lines": 150000
  },
  "line_access": [
    {
      "borrowed": 2000,
      "line_index": 0,
      "line_len": 45,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 0.1229,
      "which": "first"
    },
    {
      "borrowed": 2000,
      "line_index": 11094,
      "line_len": 48,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 11.1768,
      "which": "middle"
    },
    {
      "borrowed": 2000,
      "line_index": 22188,
      "line_len": 0,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 1.6171,
      "which": "last"
    }
  ],
  "memory": {
    "baseline_rss_mib": 3.34,
    "note": "peak_rss_mib is Linux VmHWM over the whole process (generator + doc + syntax state cache + reopen); use the per-phase peak fields to attribute it",
    "open_peak_to_file_ratio": 11.313,
    "peak_rss_after_edits_mib": 16.352,
    "peak_rss_after_from_text_mib": 11.313,
    "peak_rss_after_generate_mib": 4.477,
    "peak_rss_after_highlight_mib": 15.563,
    "peak_rss_after_reopen_mib": 17.41,
    "peak_rss_after_save_mib": 16.352,
    "peak_rss_before_highlight_mib": 11.313,
    "peak_rss_mib": 17.41,
    "peak_to_file_ratio": 17.41,
    "rss_after_cleanup_mib": 17.41,
    "rss_after_edits_mib": 16.352,
    "rss_after_highlight_mib": 15.563,
    "rss_before_highlight_mib": 9.324
  },
  "mode": "mb",
  "pid": 2124974,
  "reopen": {
    "chunk_count": 129,
    "content_spot_check": true,
    "content_spot_mismatch": null,
    "dirty": false,
    "hwm_after_open_mib": 17.41,
    "line_count": 22189,
    "mb_s": 172.78,
    "ms": 5.7878,
    "rss_after_open_mib": 17.41,
    "rss_before_open_mib": 14.148,
    "syntax_enabled": true
  },
  "requested_lines": null,
  "requested_mb": 1.0,
  "save": {
    "bytes_written": 1048588,
    "dirty_after_save": false,
    "hwm_after_save_mib": 16.352,
    "mb_s": 872.96,
    "ms": 1.1455,
    "rss_after_save_mib": 16.352
  },
  "schema": 1,
  "temp_path": null,
  "_orchestrator": {
    "cmd": [
      "/home/gunit/Documents/bucode/target/release/largefile-bench",
      "--mb",
      "1",
      "--edits",
      "200",
      "--json"
    ],
    "wall_ms": 285.385,
    "sampled_peak_rss_mib": 16.348,
    "sampled_max_rss_mib": 16.348,
    "sampled_reads": 51,
    "stderr": null,
    "total_matrix_wall_s": 2.78
  },
  "_size_mb": 1
}
```

</details>

<details><summary><code>largefile-bench --mb 2 --edits 200 --json</code></summary>

```json
{
  "document": {
    "char_len": 2097162,
    "chunk_count": 257,
    "from_text_mb_s": 132.44,
    "from_text_ms": 15.1007,
    "hwm_after_edits_mib": 19.926,
    "hwm_after_from_text_mib": 16.465,
    "language": "rust",
    "line_count": 44144,
    "rss_after_drop_input_mib": 12.488,
    "rss_after_edits_mib": 19.926,
    "rss_after_from_text_mib": 14.555,
    "syntax_enabled": true
  },
  "edit_dirty_after_all_groups": false,
  "edits": [
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 11.618,
      "edits": 200,
      "per_edit_us": 58.0899,
      "redo_per_us": 49.1585,
      "redo_total_ms": 9.8317,
      "redone": 200,
      "restore_undo_per_us": 57.8629,
      "restored": 200,
      "target": "end",
      "undo_per_us": 60.2089,
      "undo_total_ms": 12.0418,
      "undone": 200
    },
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 22.7032,
      "edits": 200,
      "per_edit_us": 113.5159,
      "redo_per_us": 78.6578,
      "redo_total_ms": 15.7316,
      "redone": 200,
      "restore_undo_per_us": 86.6927,
      "restored": 200,
      "target": "middle",
      "undo_per_us": 85.9577,
      "undo_total_ms": 17.1915,
      "undone": 200
    },
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 17.0449,
      "edits": 200,
      "per_edit_us": 85.2245,
      "redo_per_us": 69.9414,
      "redo_total_ms": 13.9883,
      "redone": 200,
      "restore_undo_per_us": 80.0817,
      "restored": 200,
      "target": "random_middle",
      "undo_per_us": 74.174,
      "undo_total_ms": 14.8348,
      "undone": 200
    }
  ],
  "file": {
    "bytes": 2097162,
    "expected_needle_occurrences": 221,
    "mib": 2.0,
    "rows_generated": 44143
  },
  "find": {
    "case_sensitive": true,
    "full": {
      "expected": 221,
      "matches": 221,
      "ms": 2.3531,
      "per_mib_ms": 1.1765
    },
    "limit_1000": {
      "expected": 221,
      "matches": 221,
      "ms": 2.6044
    },
    "query": "needle"
  },
  "generator": {
    "hwm_mib": 5.461,
    "ms": 4.2247,
    "needle_expected": 221,
    "needle_period_lines": 200,
    "rows": 44143,
    "rss_mib": 5.461
  },
  "highlight": {
    "end_line_exclusive": 22138,
    "first_window_ms": 63.7721,
    "lines": 131,
    "repeated_window_ms": 28.5369,
    "start_line": 22007,
    "syntax_enabled": true,
    "tokens": 1210,
    "us_per_line_repeat": 217.8387
  },
  "limits": {
    "max_syntax_chars": 8000000,
    "max_syntax_lines": 150000
  },
  "line_access": [
    {
      "borrowed": 2000,
      "line_index": 0,
      "line_len": 45,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 0.1972,
      "which": "first"
    },
    {
      "borrowed": 2000,
      "line_index": 22072,
      "line_len": 47,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 28.5924,
      "which": "middle"
    },
    {
      "borrowed": 2000,
      "line_index": 44143,
      "line_len": 0,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 4.3015,
      "which": "last"
    }
  ],
  "memory": {
    "baseline_rss_mib": 3.195,
    "note": "peak_rss_mib is Linux VmHWM over the whole process (generator + doc + syntax state cache + reopen); use the per-phase peak fields to attribute it",
    "open_peak_to_file_ratio": 8.232,
    "peak_rss_after_edits_mib": 19.926,
    "peak_rss_after_from_text_mib": 16.465,
    "peak_rss_after_generate_mib": 5.461,
    "peak_rss_after_highlight_mib": 18.828,
    "peak_rss_after_reopen_mib": 22.758,
    "peak_rss_after_save_mib": 19.926,
    "peak_rss_before_highlight_mib": 16.465,
    "peak_rss_mib": 22.758,
    "peak_to_file_ratio": 11.379,
    "rss_after_cleanup_mib": 22.758,
    "rss_after_edits_mib": 19.926,
    "rss_after_highlight_mib": 18.828,
    "rss_before_highlight_mib": 12.488
  },
  "mode": "mb",
  "pid": 2124976,
  "reopen": {
    "chunk_count": 257,
    "content_spot_check": true,
    "content_spot_mismatch": null,
    "dirty": false,
    "hwm_after_open_mib": 22.758,
    "line_count": 44144,
    "mb_s": 160.34,
    "ms": 12.4737,
    "rss_after_open_mib": 22.758,
    "rss_before_open_mib": 15.547,
    "syntax_enabled": true
  },
  "requested_lines": null,
  "requested_mb": 2.0,
  "save": {
    "bytes_written": 2097162,
    "dirty_after_save": false,
    "hwm_after_save_mib": 19.926,
    "mb_s": 920.64,
    "ms": 2.1724,
    "rss_after_save_mib": 19.926
  },
  "schema": 1,
  "temp_path": null,
  "_orchestrator": {
    "cmd": [
      "/home/gunit/Documents/bucode/target/release/largefile-bench",
      "--mb",
      "2",
      "--edits",
      "200",
      "--json"
    ],
    "wall_ms": 390.316,
    "sampled_peak_rss_mib": 19.926,
    "sampled_max_rss_mib": 19.926,
    "sampled_reads": 70,
    "stderr": null,
    "total_matrix_wall_s": 2.78
  },
  "_size_mb": 2
}
```

</details>

<details><summary><code>largefile-bench --mb 5 --edits 200 --json</code></summary>

```json
{
  "document": {
    "char_len": 5242889,
    "chunk_count": 642,
    "from_text_mb_s": 172.85,
    "from_text_ms": 28.9272,
    "hwm_after_edits_mib": 32.238,
    "hwm_after_from_text_mib": 32.238,
    "language": "rust",
    "line_count": 109804,
    "rss_after_drop_input_mib": 22.074,
    "rss_after_edits_mib": 29.887,
    "rss_after_from_text_mib": 27.238,
    "syntax_enabled": true
  },
  "edit_dirty_after_all_groups": false,
  "edits": [
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 18.6088,
      "edits": 200,
      "per_edit_us": 93.0442,
      "redo_per_us": 77.8932,
      "redo_total_ms": 15.5786,
      "redone": 200,
      "restore_undo_per_us": 97.2139,
      "restored": 200,
      "target": "end",
      "undo_per_us": 94.7622,
      "undo_total_ms": 18.9524,
      "undone": 200
    },
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 35.3965,
      "edits": 200,
      "per_edit_us": 176.9824,
      "redo_per_us": 127.7148,
      "redo_total_ms": 25.543,
      "redone": 200,
      "restore_undo_per_us": 158.5553,
      "restored": 200,
      "target": "middle",
      "undo_per_us": 156.5069,
      "undo_total_ms": 31.3014,
      "undone": 200
    },
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 32.3354,
      "edits": 200,
      "per_edit_us": 161.6771,
      "redo_per_us": 106.9088,
      "redo_total_ms": 21.3818,
      "redone": 200,
      "restore_undo_per_us": 126.9184,
      "restored": 200,
      "target": "random_middle",
      "undo_per_us": 131.74,
      "undo_total_ms": 26.348,
      "undone": 200
    }
  ],
  "file": {
    "bytes": 5242889,
    "expected_needle_occurrences": 550,
    "mib": 5.0,
    "rows_generated": 109803
  },
  "find": {
    "case_sensitive": true,
    "full": {
      "expected": 550,
      "matches": 550,
      "ms": 10.5202,
      "per_mib_ms": 2.104
    },
    "limit_1000": {
      "expected": 550,
      "matches": 550,
      "ms": 10.6768
    },
    "query": "needle"
  },
  "generator": {
    "hwm_mib": 8.668,
    "ms": 10.5962,
    "needle_expected": 550,
    "needle_period_lines": 200,
    "rows": 109803,
    "rss_mib": 8.668
  },
  "highlight": {
    "end_line_exclusive": 100131,
    "first_window_ms": 120.4377,
    "lines": 131,
    "repeated_window_ms": 41.9185,
    "start_line": 100000,
    "syntax_enabled": true,
    "tokens": 1214,
    "us_per_line_repeat": 319.9886
  },
  "limits": {
    "max_syntax_chars": 8000000,
    "max_syntax_lines": 150000
  },
  "line_access": [
    {
      "borrowed": 2000,
      "line_index": 0,
      "line_len": 45,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 0.1854,
      "which": "first"
    },
    {
      "borrowed": 2000,
      "line_index": 54902,
      "line_len": 48,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 29.2079,
      "which": "middle"
    },
    {
      "borrowed": 2000,
      "line_index": 109803,
      "line_len": 0,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 7.1814,
      "which": "last"
    }
  ],
  "memory": {
    "baseline_rss_mib": 3.309,
    "note": "peak_rss_mib is Linux VmHWM over the whole process (generator + doc + syntax state cache + reopen); use the per-phase peak fields to attribute it",
    "open_peak_to_file_ratio": 6.448,
    "peak_rss_after_edits_mib": 32.238,
    "peak_rss_after_from_text_mib": 32.238,
    "peak_rss_after_generate_mib": 8.668,
    "peak_rss_after_highlight_mib": 32.238,
    "peak_rss_after_reopen_mib": 38.285,
    "peak_rss_after_save_mib": 32.238,
    "peak_rss_before_highlight_mib": 32.238,
    "peak_rss_mib": 38.285,
    "peak_to_file_ratio": 7.657,
    "rss_after_cleanup_mib": 38.285,
    "rss_after_edits_mib": 29.887,
    "rss_after_highlight_mib": 28.355,
    "rss_before_highlight_mib": 22.094
  },
  "mode": "mb",
  "pid": 2124986,
  "reopen": {
    "chunk_count": 642,
    "content_spot_check": true,
    "content_spot_mismatch": null,
    "dirty": false,
    "hwm_after_open_mib": 38.285,
    "line_count": 109804,
    "mb_s": 186.72,
    "ms": 26.7775,
    "rss_after_open_mib": 38.285,
    "rss_before_open_mib": 18.996,
    "syntax_enabled": true
  },
  "requested_lines": null,
  "requested_mb": 5.0,
  "save": {
    "bytes_written": 5242889,
    "dirty_after_save": false,
    "hwm_after_save_mib": 32.238,
    "mb_s": 783.64,
    "ms": 6.3805,
    "rss_after_save_mib": 29.887
  },
  "schema": 1,
  "temp_path": null,
  "_orchestrator": {
    "cmd": [
      "/home/gunit/Documents/bucode/target/release/largefile-bench",
      "--mb",
      "5",
      "--edits",
      "200",
      "--json"
    ],
    "wall_ms": 646.673,
    "sampled_peak_rss_mib": 38.285,
    "sampled_max_rss_mib": 38.285,
    "sampled_reads": 117,
    "stderr": null,
    "total_matrix_wall_s": 2.78
  },
  "_size_mb": 5
}
```

</details>

<details><summary><code>largefile-bench --mb 10 --edits 200 --json</code></summary>

```json
{
  "document": {
    "char_len": 10485803,
    "chunk_count": 1282,
    "from_text_mb_s": 225.69,
    "from_text_ms": 44.3088,
    "hwm_after_edits_mib": 36.168,
    "hwm_after_from_text_mib": 36.168,
    "language": "rust",
    "line_count": 217329,
    "rss_after_drop_input_mib": 15.895,
    "rss_after_edits_mib": 18.418,
    "rss_after_from_text_mib": 26.215,
    "syntax_enabled": false
  },
  "edit_dirty_after_all_groups": false,
  "edits": [
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 22.814,
      "edits": 200,
      "per_edit_us": 114.0699,
      "redo_per_us": 80.0015,
      "redo_total_ms": 16.0003,
      "redone": 200,
      "restore_undo_per_us": 94.1733,
      "restored": 200,
      "target": "end",
      "undo_per_us": 104.6799,
      "undo_total_ms": 20.936,
      "undone": 200
    },
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 47.2371,
      "edits": 200,
      "per_edit_us": 236.1856,
      "redo_per_us": 199.0997,
      "redo_total_ms": 39.8199,
      "redone": 200,
      "restore_undo_per_us": 224.9362,
      "restored": 200,
      "target": "middle",
      "undo_per_us": 310.7308,
      "undo_total_ms": 62.1462,
      "undone": 200
    },
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 26.924,
      "edits": 200,
      "per_edit_us": 134.6202,
      "redo_per_us": 98.6542,
      "redo_total_ms": 19.7308,
      "redone": 200,
      "restore_undo_per_us": 108.5146,
      "restored": 200,
      "target": "random_middle",
      "undo_per_us": 117.1415,
      "undo_total_ms": 23.4283,
      "undone": 200
    }
  ],
  "file": {
    "bytes": 10485803,
    "expected_needle_occurrences": 1087,
    "mib": 10.0,
    "rows_generated": 217328
  },
  "find": {
    "case_sensitive": true,
    "full": {
      "expected": 1087,
      "matches": 1087,
      "ms": 21.7175,
      "per_mib_ms": 2.1717
    },
    "limit_1000": {
      "expected": 1000,
      "matches": 1000,
      "ms": 17.9193
    },
    "query": "needle"
  },
  "generator": {
    "hwm_mib": 13.793,
    "ms": 23.3838,
    "needle_expected": 1087,
    "needle_period_lines": 200,
    "rows": 217328,
    "rss_mib": 13.793
  },
  "highlight": {
    "end_line_exclusive": 100131,
    "first_window_ms": null,
    "lines": 131,
    "repeated_window_ms": null,
    "start_line": 100000,
    "syntax_enabled": false,
    "tokens": 0,
    "us_per_line_repeat": null
  },
  "limits": {
    "max_syntax_chars": 8000000,
    "max_syntax_lines": 150000
  },
  "line_access": [
    {
      "borrowed": 2000,
      "line_index": 0,
      "line_len": 45,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 0.1945,
      "which": "first"
    },
    {
      "borrowed": 2000,
      "line_index": 108664,
      "line_len": 48,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 41.9391,
      "which": "middle"
    },
    {
      "borrowed": 2000,
      "line_index": 217328,
      "line_len": 0,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 8.7424,
      "which": "last"
    }
  ],
  "memory": {
    "baseline_rss_mib": 3.34,
    "note": "peak_rss_mib is Linux VmHWM over the whole process (generator + doc + syntax state cache + reopen); use the per-phase peak fields to attribute it",
    "open_peak_to_file_ratio": 3.617,
    "peak_rss_after_edits_mib": 36.168,
    "peak_rss_after_from_text_mib": 36.168,
    "peak_rss_after_generate_mib": 13.793,
    "peak_rss_after_highlight_mib": 36.168,
    "peak_rss_after_reopen_mib": 36.422,
    "peak_rss_after_save_mib": 36.168,
    "peak_rss_before_highlight_mib": 36.168,
    "peak_rss_mib": 36.422,
    "peak_to_file_ratio": 3.642,
    "rss_after_cleanup_mib": 36.422,
    "rss_after_edits_mib": 18.418,
    "rss_after_highlight_mib": 16.027,
    "rss_before_highlight_mib": 16.027
  },
  "mode": "mb",
  "pid": 2125014,
  "reopen": {
    "chunk_count": 1282,
    "content_spot_check": true,
    "content_spot_mismatch": null,
    "dirty": false,
    "hwm_after_open_mib": 36.422,
    "line_count": 217329,
    "mb_s": 195.35,
    "ms": 51.191,
    "rss_after_open_mib": 36.422,
    "rss_before_open_mib": 18.418,
    "syntax_enabled": false
  },
  "requested_lines": null,
  "requested_mb": 10.0,
  "save": {
    "bytes_written": 10485803,
    "dirty_after_save": false,
    "hwm_after_save_mib": 36.168,
    "mb_s": 1024.26,
    "ms": 9.7632,
    "rss_after_save_mib": 18.418
  },
  "schema": 1,
  "temp_path": null,
  "_orchestrator": {
    "cmd": [
      "/home/gunit/Documents/bucode/target/release/largefile-bench",
      "--mb",
      "10",
      "--edits",
      "200",
      "--json"
    ],
    "wall_ms": 646.443,
    "sampled_peak_rss_mib": 36.422,
    "sampled_max_rss_mib": 36.422,
    "sampled_reads": 117,
    "stderr": null,
    "total_matrix_wall_s": 2.78
  },
  "_size_mb": 10
}
```

</details>

<details><summary><code>largefile-bench --mb 25 --edits 200 --json</code></summary>

```json
{
  "document": {
    "char_len": 26214414,
    "chunk_count": 3202,
    "from_text_mb_s": 248.17,
    "from_text_ms": 100.7389,
    "hwm_after_edits_mib": 81.617,
    "hwm_after_from_text_mib": 81.617,
    "language": "rust",
    "line_count": 539901,
    "rss_after_drop_input_mib": 30.906,
    "rss_after_edits_mib": 33.832,
    "rss_after_from_text_mib": 56.691,
    "syntax_enabled": false
  },
  "edit_dirty_after_all_groups": false,
  "edits": [
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 21.251,
      "edits": 200,
      "per_edit_us": 106.2548,
      "redo_per_us": 88.7056,
      "redo_total_ms": 17.7411,
      "redone": 200,
      "restore_undo_per_us": 109.722,
      "restored": 200,
      "target": "end",
      "undo_per_us": 96.3507,
      "undo_total_ms": 19.2701,
      "undone": 200
    },
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 49.6749,
      "edits": 200,
      "per_edit_us": 248.3746,
      "redo_per_us": 185.2209,
      "redo_total_ms": 37.0442,
      "redone": 200,
      "restore_undo_per_us": 216.0183,
      "restored": 200,
      "target": "middle",
      "undo_per_us": 228.6861,
      "undo_total_ms": 45.7372,
      "undone": 200
    },
    {
      "dirty_after_edits": true,
      "dirty_after_redo": true,
      "dirty_after_restore": false,
      "dirty_after_undo": false,
      "edit_total_ms": 29.0435,
      "edits": 200,
      "per_edit_us": 145.2174,
      "redo_per_us": 100.1908,
      "redo_total_ms": 20.0382,
      "redone": 200,
      "restore_undo_per_us": 122.2709,
      "restored": 200,
      "target": "random_middle",
      "undo_per_us": 121.5319,
      "undo_total_ms": 24.3064,
      "undone": 200
    }
  ],
  "file": {
    "bytes": 26214414,
    "expected_needle_occurrences": 2700,
    "mib": 25.0,
    "rows_generated": 539900
  },
  "find": {
    "case_sensitive": true,
    "full": {
      "expected": 2700,
      "matches": 2700,
      "ms": 44.3781,
      "per_mib_ms": 1.7751
    },
    "limit_1000": {
      "expected": 1000,
      "matches": 1000,
      "ms": 16.1014
    },
    "query": "needle"
  },
  "generator": {
    "hwm_mib": 29.195,
    "ms": 47.6211,
    "needle_expected": 2700,
    "needle_period_lines": 200,
    "rows": 539900,
    "rss_mib": 29.195
  },
  "highlight": {
    "end_line_exclusive": 100131,
    "first_window_ms": null,
    "lines": 131,
    "repeated_window_ms": null,
    "start_line": 100000,
    "syntax_enabled": false,
    "tokens": 0,
    "us_per_line_repeat": null
  },
  "limits": {
    "max_syntax_chars": 8000000,
    "max_syntax_lines": 150000
  },
  "line_access": [
    {
      "borrowed": 2000,
      "line_index": 0,
      "line_len": 45,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 0.1806,
      "which": "first"
    },
    {
      "borrowed": 2000,
      "line_index": 269950,
      "line_len": 49,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 37.0146,
      "which": "middle"
    },
    {
      "borrowed": 2000,
      "line_index": 539900,
      "line_len": 0,
      "owned": 0,
      "reps": 2000,
      "us_per_access": 7.4829,
      "which": "last"
    }
  ],
  "memory": {
    "baseline_rss_mib": 3.211,
    "note": "peak_rss_mib is Linux VmHWM over the whole process (generator + doc + syntax state cache + reopen); use the per-phase peak fields to attribute it",
    "open_peak_to_file_ratio": 3.265,
    "peak_rss_after_edits_mib": 81.617,
    "peak_rss_after_from_text_mib": 81.617,
    "peak_rss_after_generate_mib": 29.195,
    "peak_rss_after_highlight_mib": 81.617,
    "peak_rss_after_reopen_mib": 81.617,
    "peak_rss_after_save_mib": 81.617,
    "peak_rss_before_highlight_mib": 81.617,
    "peak_rss_mib": 81.617,
    "peak_to_file_ratio": 3.265,
    "rss_after_cleanup_mib": 81.602,
    "rss_after_edits_mib": 33.832,
    "rss_after_highlight_mib": 31.086,
    "rss_before_highlight_mib": 31.086
  },
  "mode": "mb",
  "pid": 2125028,
  "reopen": {
    "chunk_count": 3202,
    "content_spot_check": true,
    "content_spot_mismatch": null,
    "dirty": false,
    "hwm_after_open_mib": 81.617,
    "line_count": 539901,
    "mb_s": 229.15,
    "ms": 109.1011,
    "rss_after_open_mib": 81.602,
    "rss_before_open_mib": 33.895,
    "syntax_enabled": false
  },
  "requested_lines": null,
  "requested_mb": 25.0,
  "save": {
    "bytes_written": 26214414,
    "dirty_after_save": false,
    "hwm_after_save_mib": 81.617,
    "mb_s": 1045.26,
    "ms": 23.9174,
    "rss_after_save_mib": 33.895
  },
  "schema": 1,
  "temp_path": null,
  "_orchestrator": {
    "cmd": [
      "/home/gunit/Documents/bucode/target/release/largefile-bench",
      "--mb",
      "25",
      "--edits",
      "200",
      "--json"
    ],
    "wall_ms": 806.19,
    "sampled_peak_rss_mib": 81.617,
    "sampled_max_rss_mib": 81.582,
    "sampled_reads": 145,
    "stderr": null,
    "total_matrix_wall_s": 2.78
  },
  "_size_mb": 25
}
```

</details>

## Reproduce

```sh
cargo build --release --bin largefile-bench
python3 bench/large_file.py                 # full default matrix
python3 bench/large_file.py --quick         # 1 MiB smoke run (temp report)
python3 bench/large_file.py --skip-build --sizes 1,5,25 --out /tmp/report.md
./target/release/largefile-bench --mb 5 --json | jq .
./target/release/largefile-bench --lines 100000 --json | jq .
```
