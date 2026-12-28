//! Large-file benchmark for bucode's rope-backed `TextDocument`.
//!
//! Generates a synthetic Rust-like file (either from `--mb` or `--lines`),
//! then measures construction, random-access line reads, search, syntax
//! highlighting of a visible window, single-char edits with undo/redo, atomic
//! save, and reopening from disk. A JSON object with every raw metric is
//! printed to stdout; diagnostics (only with `--verbose`) go to stderr.
//!
//! Examples:
//!   largefile-bench --mb 5 --json
//!   largefile-bench --lines 100000 --json
//!   largefile-bench --mb 5 --out /tmp/result.json
//!
//! Notes:
//! * `MB` means MiB (1,048,576 bytes), matching the rest of `bench/`.
//! * `peak_rss_mib` is Linux `VmHWM` from `/proc/self/status`, so it includes
//!   the generator buffer as well as the document. Each run should be one
//!   fresh process (the orchestrator does this) for per-size peak attribution.
//! * The window highlight is measured sequentially over 131 lines; when the
//!   file is small the window is placed near the middle. `syntax_enabled` is
//!   false above `model::syntax::{MAX_SYNTAX_LINES, MAX_SYNTAX_CHARS}`.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::hint::black_box;
use std::io::Write as _;
use std::path::PathBuf;
use std::time::Instant;

use bucode::model::document::{Position, TextDocument};
use bucode::model::syntax::{MAX_SYNTAX_CHARS, MAX_SYNTAX_LINES};
use serde_json::{Value, json};

/// Every this many generated lines carries the literal `needle`.
const NEEDLE_PERIOD: usize = 200;
/// Lines per measured highlight window.
const HIGHLIGHT_WINDOW: usize = 131;
/// Default measured single-char edits per target position.
const DEFAULT_EDITS: usize = 200;
/// Repetitions for the line-access microbenchmark.
const LINE_ACCESS_REPS: usize = 2_000;

struct Args {
    mb: Option<f64>,
    lines: Option<usize>,
    edits: usize,
    out: Option<PathBuf>,
    verbose: bool,
    keep: bool,
}

fn usage() -> ! {
    eprintln!(
        "usage: largefile-bench (--mb <n> | --lines <n>) [--edits <n>] [--json] [--out <path>] [--keep] [--verbose]"
    );
    std::process::exit(2);
}

fn parse_args() -> Args {
    let mut args = Args {
        mb: None,
        lines: None,
        edits: DEFAULT_EDITS,
        out: None,
        verbose: false,
        keep: false,
    };
    let mut it = std::env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--mb" => {
                let v = it.next().unwrap_or_else(|| usage());
                args.mb = Some(v.parse().unwrap_or_else(|_| usage()));
            }
            "--lines" => {
                let v = it.next().unwrap_or_else(|| usage());
                args.lines = Some(v.parse().unwrap_or_else(|_| usage()));
            }
            "--edits" => {
                let v = it.next().unwrap_or_else(|| usage());
                args.edits = v.parse().unwrap_or_else(|_| usage());
            }
            "--out" => {
                let v = it.next().unwrap_or_else(|| usage());
                args.out = Some(PathBuf::from(v));
            }
            // JSON is the only stdout format; accepted for explicitness.
            "--json" => {}
            "--keep" => args.keep = true,
            "--verbose" | "-v" => args.verbose = true,
            "--help" | "-h" => usage(),
            other => {
                eprintln!("unknown argument: {other}");
                usage();
            }
        }
    }
    if args.mb.is_none() == args.lines.is_none() {
        eprintln!("pass exactly one of --mb <n> or --lines <n>");
        usage();
    }
    if let Some(mb) = args.mb {
        if !mb.is_finite() || mb <= 0.0 {
            eprintln!("--mb must be a positive finite number");
            usage();
        }
    } else if args.lines == Some(0) {
        eprintln!("--lines must be > 0");
        usage();
    }
    if args.edits == 0 {
        eprintln!("--edits must be > 0");
        usage();
    }
    args
}

/// Remove the temporary document on every exit path, including panics;
/// `--keep` disarms the guard.
struct TempFileGuard {
    path: PathBuf,
    active: bool,
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

// ---- /proc memory ---------------------------------------------------------

fn status_kib(field: &str) -> Option<u64> {
    let text = std::fs::read_to_string("/proc/self/status").ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix(field) {
            let mut parts = rest.split_whitespace();
            let value = parts.next()?;
            let unit = parts.next()?;
            if unit != "kB" {
                return None;
            }
            return value.parse().ok();
        }
    }
    None
}

fn kib_to_mib(kib: Option<u64>) -> Option<f64> {
    kib.map(|k| (k as f64 / 1024.0 * 1000.0).round() / 1000.0)
}

fn rss_mib() -> Option<f64> {
    kib_to_mib(status_kib("VmRSS:"))
}

fn hwm_mib() -> Option<f64> {
    kib_to_mib(status_kib("VmHWM:"))
}

// ---- synthetic input ------------------------------------------------------

/// Write one realistic Rust-like line (~40-60 bytes + newline). Lines whose
/// index is a multiple of `NEEDLE_PERIOD` contain the exact token `needle` as
/// a trailing comment.
fn write_line(i: usize, out: &mut String) {
    let r = i % 1000;
    match i % 4 {
        0 => {
            let _ = write!(out, "    let v{i}: i64 = calc(&data, {r:03});");
        }
        1 => {
            let _ = write!(out, "    if v{i} > {r:03} {{ total += v{i}; }}");
        }
        2 => {
            let _ = write!(out, "    let s{i} = format!(\"row {{}}\", {r:03});");
        }
        _ => {
            let _ = write!(out, "    total = total.wrapping_add({r:03});");
        }
    }
    if i % NEEDLE_PERIOD == 0 {
        out.push_str(" // needle\n");
    } else {
        out.push_str(" // code\n");
    }
}

fn generate(target_bytes: Option<usize>, target_lines: Option<usize>) -> (String, usize) {
    let mut out = match target_bytes {
        Some(bytes) => String::with_capacity(bytes + bytes / 32 + 4096),
        None => String::with_capacity(target_lines.unwrap_or(0) * 52 + 4096),
    };
    let mut rows = 0usize;
    loop {
        if let Some(lines) = target_lines {
            if rows >= lines {
                break;
            }
        }
        if let Some(bytes) = target_bytes {
            if out.len() >= bytes {
                break;
            }
        }
        write_line(rows, &mut out);
        rows += 1;
    }
    (out, rows)
}

fn expected_needles(rows: usize) -> usize {
    if rows == 0 {
        0
    } else {
        rows.div_ceil(NEEDLE_PERIOD)
    }
}

// ---- timing helpers -------------------------------------------------------

fn ms_since(start: Instant) -> f64 {
    start.elapsed().as_secs_f64() * 1000.0
}

fn us_per(start: Instant, count: usize) -> f64 {
    start.elapsed().as_nanos() as f64 / count as f64 / 1000.0
}

fn mib_per_s(bytes: usize, ms: f64) -> f64 {
    if ms <= 0.0 {
        0.0
    } else {
        (bytes as f64 / (1024.0 * 1024.0)) / (ms / 1000.0)
    }
}

fn round(v: f64, places: i32) -> f64 {
    let factor = 10f64.powi(places);
    (v * factor).round() / factor
}

fn rss_value(v: Option<f64>) -> Value {
    match v {
        Some(m) => json!(m),
        None => Value::Null,
    }
}

// ---- line access ----------------------------------------------------------

struct LineAccess {
    index: usize,
    borrowed: usize,
    owned: usize,
    us_per_access: f64,
    line_len: usize,
}

fn measure_line_access(doc: &TextDocument, index: usize) -> LineAccess {
    let mut borrowed = 0usize;
    let mut owned = 0usize;
    let mut sink = 0usize;
    let start = Instant::now();
    for _ in 0..LINE_ACCESS_REPS {
        match doc.line(index) {
            Cow::Borrowed(s) => {
                borrowed += 1;
                sink = sink.wrapping_add(s.len());
            }
            Cow::Owned(s) => {
                owned += 1;
                sink = sink.wrapping_add(s.len());
            }
        }
    }
    let us = us_per(start, LINE_ACCESS_REPS);
    black_box(sink);
    LineAccess {
        index,
        borrowed,
        owned,
        us_per_access: round(us, 4),
        line_len: doc.line_len(index),
    }
}

// ---- edits ----------------------------------------------------------------

struct EditGroup {
    label: &'static str,
    edits: usize,
    per_edit_us: f64,
    edit_total_ms: f64,
    undone: usize,
    undo_per_us: f64,
    undo_total_ms: f64,
    redone: usize,
    redo_per_us: f64,
    redo_total_ms: f64,
    restored: usize,
    restore_undo_per_us: f64,
    dirty_after_edits: bool,
    dirty_after_undo: bool,
    dirty_after_redo: bool,
    dirty_after_restore: bool,
}

/// Precompute positions before timing so the measured edit is the document
/// mutation only. `apply_edit` is used instead of repeated typing so each
/// single-character insert is a separate undo step (`Coalesce::None`); a
/// typing run would coalesce into one undo entry.
fn edit_positions(kind: &str, doc: &TextDocument, n: usize) -> Vec<Position> {
    let line_count = doc.line_count();
    let mut out = Vec::with_capacity(n);
    match kind {
        "end" => {
            // The synthetic text ends with '\n', so the last line is empty.
            let last = line_count.saturating_sub(1);
            for k in 0..n {
                out.push(Position::new(last, k));
            }
        }
        "middle" => {
            let line = line_count / 2;
            let col = doc.line_len(line) / 2;
            for _ in 0..n {
                out.push(Position::new(line, col));
            }
        }
        "random_middle" => {
            let lo = line_count / 4;
            let hi = (line_count * 3 / 4).max(lo + 1).min(line_count.max(1));
            let mut state = 0x9E37_79B9_7F4A_7C15u64;
            for _ in 0..n {
                // SplitMix64 step, deterministic per run.
                state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
                let mut z = state;
                z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
                z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
                z ^= z >> 31;
                let line = lo + (z as usize % (hi - lo).max(1));
                let col = z as usize % (doc.line_len(line) + 1);
                out.push(Position::new(line, col));
            }
        }
        other => panic!("unknown edit target {other}"),
    }
    out
}

fn measure_edits(doc: &mut TextDocument, kind: &'static str, n: usize) -> EditGroup {
    let positions = edit_positions(kind, doc, n);

    let start = Instant::now();
    for pos in &positions {
        doc.apply_edit(*pos, *pos, "x");
    }
    let edit_total_ms = ms_since(start);
    let per_edit_us = round(edit_total_ms * 1000.0 / n as f64, 4);
    let dirty_after_edits = doc.dirty;

    let start = Instant::now();
    let mut undone = 0usize;
    for _ in 0..n {
        if doc.undo() {
            undone += 1;
        } else {
            break;
        }
    }
    let undo_total_ms = ms_since(start);
    let undo_per_us = if undone > 0 {
        round(undo_total_ms * 1000.0 / undone as f64, 4)
    } else {
        0.0
    };
    let dirty_after_undo = doc.dirty;

    let start = Instant::now();
    let mut redone = 0usize;
    for _ in 0..n {
        if doc.redo() {
            redone += 1;
        } else {
            break;
        }
    }
    let redo_total_ms = ms_since(start);
    let redo_per_us = if redone > 0 {
        round(redo_total_ms * 1000.0 / redone as f64, 4)
    } else {
        0.0
    };
    let dirty_after_redo = doc.dirty;

    // Return to the saved (original) revision, timing the restore separately.
    let start = Instant::now();
    let mut restored = 0usize;
    for _ in 0..redone {
        if doc.undo() {
            restored += 1;
        } else {
            break;
        }
    }
    let restore_total_ms = ms_since(start);
    let restore_undo_per_us = if restored > 0 {
        round(restore_total_ms * 1000.0 / restored as f64, 4)
    } else {
        0.0
    };
    let dirty_after_restore = doc.dirty;

    // Final state must be clean so the next group and save() see the pristine
    // document (`revision` back at `saved_revision`).
    assert!(
        !dirty_after_restore && restored == redone,
        "edit group {kind} did not restore saved state"
    );

    EditGroup {
        label: kind,
        edits: n,
        per_edit_us,
        edit_total_ms: round(edit_total_ms, 4),
        undone,
        undo_per_us,
        undo_total_ms: round(undo_total_ms, 4),
        redone,
        redo_per_us,
        redo_total_ms: round(redo_total_ms, 4),
        restored,
        restore_undo_per_us,
        dirty_after_edits,
        dirty_after_undo,
        dirty_after_redo,
        dirty_after_restore,
    }
}

fn edit_group_json(g: &EditGroup) -> Value {
    json!({
        "target": g.label,
        "edits": g.edits,
        "per_edit_us": g.per_edit_us,
        "edit_total_ms": g.edit_total_ms,
        "undone": g.undone,
        "undo_per_us": g.undo_per_us,
        "undo_total_ms": g.undo_total_ms,
        "redone": g.redone,
        "redo_per_us": g.redo_per_us,
        "redo_total_ms": g.redo_total_ms,
        "restored": g.restored,
        "restore_undo_per_us": g.restore_undo_per_us,
        "dirty_after_edits": g.dirty_after_edits,
        "dirty_after_undo": g.dirty_after_undo,
        "dirty_after_redo": g.dirty_after_redo,
        "dirty_after_restore": g.dirty_after_restore,
    })
}

// ---- highlight ------------------------------------------------------------

struct Highlight {
    enabled: bool,
    start_line: usize,
    end_line: usize,
    lines: usize,
    tokens: usize,
    first_window_ms: Option<f64>,
    repeated_window_ms: Option<f64>,
    us_per_line_repeat: Option<f64>,
}

fn measure_highlight(doc: &mut TextDocument) -> Highlight {
    let enabled = doc.syntax_enabled();
    let line_count = doc.line_count();
    let (start_line, window) = if line_count > 100_130 {
        // The assignment's suggested visible window at line 100_000.
        (100_000usize, HIGHLIGHT_WINDOW)
    } else if line_count > HIGHLIGHT_WINDOW {
        ((line_count / 2).saturating_sub(HIGHLIGHT_WINDOW / 2), HIGHLIGHT_WINDOW)
    } else {
        (0, line_count)
    };
    let end_line = (start_line + window).min(line_count);
    let lines = end_line.saturating_sub(start_line);
    if !enabled || lines == 0 {
        return Highlight {
            enabled,
            start_line,
            end_line,
            lines,
            tokens: 0,
            first_window_ms: if enabled { Some(0.0) } else { None },
            repeated_window_ms: if enabled { Some(0.0) } else { None },
            us_per_line_repeat: if enabled { Some(0.0) } else { None },
        };
    }

    let start = Instant::now();
    let mut tokens = 0usize;
    for i in start_line..end_line {
        tokens += doc.highlight_line(i).len();
    }
    let first_window_ms = ms_since(start);

    // Second pass over the same window: line states are already computed, so
    // this is the steady-state scroll cost after the initial parse.
    let start = Instant::now();
    let mut tokens2 = 0usize;
    for i in start_line..end_line {
        tokens2 += doc.highlight_line(i).len();
    }
    let repeated_window_ms = ms_since(start);
    debug_assert_eq!(tokens, tokens2);

    Highlight {
        enabled,
        start_line,
        end_line,
        lines,
        tokens,
        first_window_ms: Some(round(first_window_ms, 4)),
        repeated_window_ms: Some(round(repeated_window_ms, 4)),
        us_per_line_repeat: Some(round(repeated_window_ms * 1000.0 / lines as f64, 4)),
    }
}

fn highlight_json(h: &Highlight) -> Value {
    let opt = |v: Option<f64>| match v {
        Some(x) => json!(x),
        None => Value::Null,
    };
    json!({
        "syntax_enabled": h.enabled,
        "start_line": h.start_line,
        "end_line_exclusive": h.end_line,
        "lines": h.lines,
        "tokens": h.tokens,
        "first_window_ms": opt(h.first_window_ms),
        "repeated_window_ms": opt(h.repeated_window_ms),
        "us_per_line_repeat": opt(h.us_per_line_repeat),
    })
}

// ---- main -----------------------------------------------------------------

fn main() {
    let args = parse_args();

    let baseline_rss = rss_mib();
    let pid = std::process::id();
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let temp_path = std::env::temp_dir().join(format!("bucode-largefile-bench-{pid}-{nonce}.rs"));
    let _temp_guard = TempFileGuard {
        path: temp_path.clone(),
        active: !args.keep,
    };

    // ---- 1. generate + construct ----
    let gen_start = Instant::now();
    let (text, rows) = if let Some(mb) = args.mb {
        let target = (mb * 1024.0 * 1024.0).round() as usize;
        generate(Some(target), None)
    } else {
        generate(None, args.lines)
    };
    let gen_ms = ms_since(gen_start);
    let input_bytes = text.len();
    let input_mib = input_bytes as f64 / (1024.0 * 1024.0);
    let expected_needles = expected_needles(rows);
    let rss_after_generate = rss_mib();
    let hwm_after_generate = hwm_mib();
    if args.verbose {
        eprintln!(
            "[gen] {rows} rows, {input_mib:.2} MiB in {gen_ms:.1} ms, RSS {rss_after_generate:?} MiB"
        );
    }

    let open_start = Instant::now();
    let mut doc = TextDocument::from_text(Some(temp_path.clone()), &text);
    let from_text_ms = ms_since(open_start);
    let rss_after_from_text = rss_mib();
    let hwm_after_from_text = hwm_mib();
    let line_count = doc.line_count();
    let chunk_count = doc.chunk_count();
    let text_char_len = doc.char_len();
    let syntax_enabled_at_open = doc.syntax_enabled();
    let open_from_text_mb_s = mib_per_s(input_bytes, from_text_ms);
    // Drop the generator's own String; from now on only the document owns the
    // file content (keeps later RSS readings attributable to the document).
    drop(text);
    let rss_after_drop_input = rss_mib();
    if args.verbose {
        eprintln!(
            "[from_text] {from_text_ms:.2} ms, {chunk_count} chunks, {line_count} lines, RSS {rss_after_from_text:?} MiB, HWM {hwm_after_from_text:?} MiB"
        );
    }

    // ---- 2. line access ----
    let last_line = line_count.saturating_sub(1);
    let mid_line = line_count / 2;
    let line_access = [
        measure_line_access(&doc, 0),
        measure_line_access(&doc, mid_line),
        measure_line_access(&doc, last_line),
    ];
    let line_access_json: Vec<Value> = line_access
        .iter()
        .map(|la| {
            json!({
                "which": if la.index == 0 { "first" } else if la.index == last_line { "last" } else { "middle" },
                "line_index": la.index,
                "line_len": la.line_len,
                "reps": LINE_ACCESS_REPS,
                "borrowed": la.borrowed,
                "owned": la.owned,
                "us_per_access": la.us_per_access,
            })
        })
        .collect();

    // ---- 3. find_all ----
    let find_start = Instant::now();
    let matches_1000 = doc.find_all("needle", true, 1000);
    let find_1000_ms = ms_since(find_start);
    let find_full_start = Instant::now();
    let matches_all = doc.find_all("needle", true, usize::MAX);
    let find_all_ms = ms_since(find_full_start);
    let find_ci_start = Instant::now();
    let matches_ci = doc.find_all("NEEDLE", false, usize::MAX);
    let find_ci_ms = ms_since(find_ci_start);
    let expected_returned_1000 = expected_needles.min(1000);
    assert_eq!(
        matches_1000.len(),
        expected_returned_1000,
        "find_all(limit=1000) returned unexpected match count"
    );
    assert_eq!(
        matches_all.len(),
        expected_needles,
        "find_all(limit=max) returned unexpected match count"
    );
    assert_eq!(
        matches_ci.len(),
        expected_needles,
        "case-insensitive find_all returned unexpected match count"
    );
    if args.verbose {
        eprintln!(
            "[find] limit=1000: {find_1000_ms:.3} ms ({} matches); full: {find_all_ms:.3} ms ({} matches)",
            matches_1000.len(),
            matches_all.len()
        );
    }

    // ---- 4. syntax highlight of a visible window ----
    let rss_before_highlight = rss_mib();
    let hwm_before_highlight = hwm_mib();
    let highlight = measure_highlight(&mut doc);
    let rss_after_highlight = rss_mib();
    let hwm_after_highlight = hwm_mib();
    if args.verbose {
        eprintln!(
            "[highlight] enabled={} lines {}..{} first={:?} ms repeat={:?} ms, RSS {:?} -> {:?} MiB",
            highlight.enabled,
            highlight.start_line,
            highlight.end_line,
            highlight.first_window_ms,
            highlight.repeated_window_ms,
            rss_before_highlight,
            rss_after_highlight
        );
    }

    // ---- 5. edits, undo, redo ----
    let edit_groups = [
        measure_edits(&mut doc, "end", args.edits),
        measure_edits(&mut doc, "middle", args.edits),
        measure_edits(&mut doc, "random_middle", args.edits),
    ];
    let edit_groups_json: Vec<Value> = edit_groups.iter().map(edit_group_json).collect();
    let dirty_after_all_edits = doc.dirty;
    let rss_after_edits = rss_mib();
    let hwm_after_edits = hwm_mib();

    // ---- 6. save to temp path ----
    let save_start = Instant::now();
    doc.save().expect("save benchmark document");
    let save_ms = ms_since(save_start);
    let save_mb_s = mib_per_s(input_bytes, save_ms);
    let saved_meta = std::fs::metadata(&temp_path).ok();
    let saved_bytes = saved_meta.as_ref().map(|m| m.len() as usize).unwrap_or(0);
    assert_eq!(
        saved_bytes, input_bytes,
        "save() wrote unexpected byte count"
    );
    let dirty_after_save = doc.dirty;
    let rss_after_save = rss_mib();
    let hwm_after_save = hwm_mib();

    // ---- 7. drop document, reopen from disk ----
    drop(doc);
    let rss_before_reopen = rss_mib();
    let reopen_start = Instant::now();
    let reopened = TextDocument::open(&temp_path).expect("reopen benchmark document");
    let reopen_ms = ms_since(reopen_start);
    let reopen_mb_s = mib_per_s(input_bytes, reopen_ms);
    let rss_after_reopen = rss_mib();
    let hwm_after_reopen = hwm_mib();
    let mut spot_check = true;
    let mut spot_mismatch = String::new();
    if reopened.line_count() != line_count {
        spot_check = false;
        spot_mismatch = format!(
            "line_count {} != {}",
            reopened.line_count(),
            line_count
        );
    } else {
        for idx in [0usize, mid_line, last_line] {
            let expected = {
                let mut s = String::new();
                if idx < rows {
                    write_line(idx, &mut s);
                    // strip trailing newline
                    s.pop();
                }
                s
            };
            let actual = reopened.line(idx);
            if actual.as_ref() != expected {
                spot_check = false;
                spot_mismatch = format!("line {idx} mismatch");
                break;
            }
        }
    }
    let reopen_chunk_count = reopened.chunk_count();
    let reopen_line_count = reopened.line_count();
    let reopen_syntax_enabled = reopened.syntax_enabled();
    let reopen_dirty = reopened.dirty;
    drop(reopened);

    let hwm_final = hwm_mib();
    let rss_final = rss_mib();

    let result = json!({
        "schema": 1,
        "pid": pid,
        "mode": if args.mb.is_some() { "mb" } else { "lines" },
        "requested_mb": args.mb,
        "requested_lines": args.lines,
        "temp_path": if args.keep { Some(temp_path.to_string_lossy().into_owned()) } else { None },
        "generator": {
            "rows": rows,
            "needle_period_lines": NEEDLE_PERIOD,
            "needle_expected": expected_needles,
            "ms": round(gen_ms, 4),
            "rss_mib": rss_value(rss_after_generate),
            "hwm_mib": rss_value(hwm_after_generate),
        },
        "file": {
            "bytes": input_bytes,
            "mib": round(input_mib, 4),
            "rows_generated": rows,
            "expected_needle_occurrences": expected_needles,
        },
        "document": {
            "from_text_ms": round(from_text_ms, 4),
            "from_text_mb_s": round(open_from_text_mb_s, 2),
            "line_count": line_count,
            "char_len": text_char_len,
            "chunk_count": chunk_count,
            "syntax_enabled": syntax_enabled_at_open,
            "language": "rust",
            "rss_after_from_text_mib": rss_value(rss_after_from_text),
            "hwm_after_from_text_mib": rss_value(hwm_after_from_text),
            "rss_after_drop_input_mib": rss_value(rss_after_drop_input),
            "rss_after_edits_mib": rss_value(rss_after_edits),
            "hwm_after_edits_mib": rss_value(hwm_after_edits),
        },
        "line_access": line_access_json,
        "find": {
            "query": "needle",
            "case_sensitive": true,
            "limit_1000": {
                "ms": round(find_1000_ms, 4),
                "matches": matches_1000.len(),
                "expected": expected_returned_1000,
            },
            "full": {
                "ms": round(find_all_ms, 4),
                "matches": matches_all.len(),
                "expected": expected_needles,
                "per_mib_ms": if input_mib > 0.0 { round(find_all_ms / input_mib, 4) } else { 0.0 },
            },
            "case_insensitive": {
                "ms": round(find_ci_ms, 4),
                "matches": matches_ci.len(),
                "expected": expected_needles,
                "per_mib_ms": if input_mib > 0.0 { round(find_ci_ms / input_mib, 4) } else { 0.0 },
            },
        },
        "highlight": highlight_json(&highlight),
        "edits": edit_groups_json,
        "edit_dirty_after_all_groups": dirty_after_all_edits,
        "save": {
            "ms": round(save_ms, 4),
            "mb_s": round(save_mb_s, 2),
            "bytes_written": saved_bytes,
            "dirty_after_save": dirty_after_save,
            "rss_after_save_mib": rss_value(rss_after_save),
            "hwm_after_save_mib": rss_value(hwm_after_save),
        },
        "reopen": {
            "ms": round(reopen_ms, 4),
            "mb_s": round(reopen_mb_s, 2),
            "line_count": reopen_line_count,
            "chunk_count": reopen_chunk_count,
            "syntax_enabled": reopen_syntax_enabled,
            "dirty": reopen_dirty,
            "content_spot_check": spot_check,
            "content_spot_mismatch": if spot_check { None } else { Some(spot_mismatch) },
            "rss_before_open_mib": rss_value(rss_before_reopen),
            "rss_after_open_mib": rss_value(rss_after_reopen),
            "hwm_after_open_mib": rss_value(hwm_after_reopen),
        },
        "memory": {
            "baseline_rss_mib": rss_value(baseline_rss),
            "peak_rss_mib": rss_value(hwm_final),
            "peak_rss_after_generate_mib": rss_value(hwm_after_generate),
            "peak_rss_after_from_text_mib": rss_value(hwm_after_from_text),
            "peak_rss_before_highlight_mib": rss_value(hwm_before_highlight),
            "rss_before_highlight_mib": rss_value(rss_before_highlight),
            "rss_after_highlight_mib": rss_value(rss_after_highlight),
            "peak_rss_after_highlight_mib": rss_value(hwm_after_highlight),
            "rss_after_edits_mib": rss_value(rss_after_edits),
            "peak_rss_after_edits_mib": rss_value(hwm_after_edits),
            "peak_rss_after_save_mib": rss_value(hwm_after_save),
            "peak_rss_after_reopen_mib": rss_value(hwm_after_reopen),
            "rss_after_cleanup_mib": rss_value(rss_final),
            "peak_to_file_ratio": match hwm_final {
                Some(peak) if input_mib > 0.0 => Some(round(peak / input_mib, 3)),
                _ => None,
            },
            "open_peak_to_file_ratio": match hwm_after_from_text {
                Some(peak) if input_mib > 0.0 => Some(round(peak / input_mib, 3)),
                _ => None,
            },
            "note": "peak_rss_mib is Linux VmHWM over the whole process (generator + doc + syntax state cache + reopen); use the per-phase peak fields to attribute it",
        },
        "limits": {
            "max_syntax_lines": MAX_SYNTAX_LINES,
            "max_syntax_chars": MAX_SYNTAX_CHARS,
        },
    });

    let pretty = serde_json::to_string_pretty(&result).expect("serialize result");
    if let Some(out) = &args.out {
        let mut file = std::fs::File::create(out).expect("create --out file");
        file.write_all(pretty.as_bytes()).expect("write --out file");
        file.write_all(b"\n").expect("write --out newline");
    }
    println!("{pretty}");
}
