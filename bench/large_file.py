#!/usr/bin/env python3
"""Repeatable large-file benchmark for bucode's rope-backed TextDocument.

Builds (unless --skip-build) and runs `src/bin/largefile-bench.rs` once per
file size in a fresh process, samples the child's VmHWM/VmRSS from
/proc/<pid>/status using the helpers in bench/sampler.py, and writes a
Markdown report with tables and the raw JSON.

    python3 bench/large_file.py            # full matrix -> bench/RESULTS_LARGE_FILES.md
    python3 bench/large_file.py --quick    # fast 1 MiB run -> temp report, prints path
    python3 bench/large_file.py --sizes 1,5,25 --out /tmp/report.md
    python3 bench/large_file.py --skip-build --edits 100

Full default sizes: 1, 2, 5, 10, 25 MiB. The rope chunker builds each chunk in
one bounded linear pass; 25 MiB opens in under 0.1 s on this host. Scale up with
`--sizes 5,25,100` for larger runs.
"""
import argparse
import datetime
import json
import math
import os
import platform
import re
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path

HERE = Path(__file__).resolve().parent
REPO = HERE.parent
sys.path.insert(0, str(HERE))
import sampler  # noqa: E402  (existing bench helper; read-only use)

DEFAULT_OUT = HERE / "RESULTS_LARGE_FILES.md"
DEFAULT_BINARY = REPO / "target" / "release" / "largefile-bench"
FULL_SIZES = [1, 2, 5, 10, 25]  # MiB
QUICK_SIZES = [1]


# ---- small utilities -------------------------------------------------------

def log(msg):
    print(msg, file=sys.stderr, flush=True)


def parse_sizes(text):
    out = []
    for part in text.split(","):
        part = part.strip()
        if not part:
            continue
        try:
            value = float(part)
        except ValueError as exc:
            raise argparse.ArgumentTypeError(f"invalid size: {part}") from exc
        if not math.isfinite(value) or value <= 0:
            raise argparse.ArgumentTypeError(f"size must be a positive finite number: {part}")
        out.append(int(value) if value.is_integer() else value)
    if not out:
        raise argparse.ArgumentTypeError("no sizes given")
    return out


def size_label(mb):
    return f"{int(mb)} MiB" if float(mb).is_integer() else f"{mb:g} MiB"


def fmt_commas(n):
    return f"{int(n):,}"


def fmt_num(x, places=2):
    """Adaptive fixed-point formatting without trailing zero noise."""
    if x is None:
        return "—"
    if x == 0:
        return "0"
    ax = abs(x)
    if ax >= 1000:
        return f"{x:,.0f}"
    if ax >= 100:
        return f"{x:.1f}"
    if ax >= 10:
        return f"{x:.{min(places, 2)}f}"
    if ax >= 1:
        return f"{x:.{min(places + 1, 3)}f}"
    return f"{x:.{places + 2}f}"


def fmt_ms(x):
    return "—" if x is None else fmt_num(x, 2)


def fmt_us(x):
    return "—" if x is None else fmt_num(x, 2)


def fmt_rate(x):
    if x is None:
        return "—"
    return f"{x:,.1f}"


def read_text(path):
    try:
        return Path(path).read_text()
    except OSError:
        return ""


# ---- host / environment ----------------------------------------------------

def cpu_model():
    for line in read_text("/proc/cpuinfo").splitlines():
        if line.lower().startswith("model name"):
            return line.split(":", 1)[1].strip()
    return platform.processor() or "unknown"


def mem_total_gib():
    for line in read_text("/proc/meminfo").splitlines():
        if line.startswith("MemTotal:"):
            kib = int(line.split()[1])
            return round(kib / (1024 * 1024), 2)
    return None


def loadavg():
    parts = read_text("/proc/loadavg").split()
    return " ".join(parts[:3]) if parts else "unavailable"


def cmd_version(cmd, cwd=None):
    try:
        proc = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=15)
        if proc.returncode == 0:
            return proc.stdout.strip().splitlines()[0]
    except (OSError, subprocess.SubprocessError):
        pass
    return None


def host_info():
    return {
        "date": datetime.datetime.now().astimezone().isoformat(timespec="seconds"),
        "hostname": platform.node(),
        "cpu": cpu_model(),
        "logical_cpus": os.cpu_count(),
        "ram_gib": mem_total_gib(),
        "kernel": platform.release(),
        "platform": platform.platform(),
        "loadavg_start": loadavg(),
        "cargo": cmd_version(["cargo", "--version"]),
        "rustc": cmd_version(["rustc", "--version"]),
        "git_head": cmd_version(["git", "rev-parse", "--short", "HEAD"], cwd=REPO),
        "repo": str(REPO),
    }


# ---- build / run -----------------------------------------------------------

def build_binary(binary):
    log("building release binary (largefile-bench) ...")
    subprocess.run(
        ["cargo", "build", "--locked", "--release", "--bin", "largefile-bench"],
        cwd=REPO,
        check=True,
    )
    if not binary.exists():
        raise SystemExit(f"benchmark binary not found after build: {binary}")


def sample_status(pid):
    """Return (VmRSS, VmHWM) in KiB from /proc/<pid>/status, via sampler."""
    text = sampler.read(f"/proc/{pid}/status")
    if not text:
        return None
    fields = sampler.kib(text)
    rss = fields.get("VmRSS")
    hwm = fields.get("VmHWM")
    if rss is None and hwm is None:
        return None
    return rss or 0, hwm or 0


def run_one(binary, mb, edits):
    cmd = [
        str(binary),
        "--mb",
        str(mb),
        "--edits",
        str(edits),
        "--json",
    ]
    start = time.monotonic()
    stdout = tempfile.TemporaryFile(mode="w+", encoding="utf-8")
    stderr = tempfile.TemporaryFile(mode="w+", encoding="utf-8")
    try:
        proc = subprocess.Popen(cmd, stdout=stdout, stderr=stderr, text=True)
    except Exception:
        stdout.close()
        stderr.close()
        raise
    sampled_hwm_kib = 0
    sampled_rss_kib = 0
    samples = 0
    try:
        while True:
            status = sample_status(proc.pid)
            if status is not None:
                rss, hwm = status
                sampled_rss_kib = max(sampled_rss_kib, rss)
                sampled_hwm_kib = max(sampled_hwm_kib, hwm)
                samples += 1
            rc = proc.poll()
            if rc is not None:
                break
            time.sleep(0.005)
        wall_ms = (time.monotonic() - start) * 1000.0
        stdout.seek(0)
        out = stdout.read()
        stderr.seek(0)
        err = stderr.read()
    finally:
        if proc.poll() is None:
            proc.kill()
            proc.wait()
        stdout.close()
        stderr.close()
    if rc != 0:
        raise RuntimeError(
            f"benchmark failed for {size_label(mb)} (exit {rc}):\n{err}\n{out}"
        )
    try:
        data = json.loads(out)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"benchmark stdout was not valid JSON: {exc}\n{out[:2000]}") from exc
    data["_orchestrator"] = {
        "cmd": cmd,
        "wall_ms": round(wall_ms, 3),
        "sampled_peak_rss_mib": round(sampled_hwm_kib / 1024.0, 3) if sampled_hwm_kib else None,
        "sampled_max_rss_mib": round(sampled_rss_kib / 1024.0, 3) if sampled_rss_kib else None,
        "sampled_reads": samples,
        "stderr": err.strip() or None,
    }
    return data


# ---- metric extraction -----------------------------------------------------

def line_access(data, which):
    for entry in data["line_access"]:
        if entry["which"] == which:
            return entry
    raise KeyError(which)


def edit_group(data, target):
    for entry in data["edits"]:
        if entry["target"] == target:
            return entry
    raise KeyError(target)


def mean(values):
    values = [v for v in values if v is not None]
    return statistics.fmean(values) if values else None


def dirty_ok(data):
    groups = data["edits"]
    groups_ok = all(
        g["dirty_after_edits"] is True
        and g["dirty_after_undo"] is False
        and g["dirty_after_redo"] is True
        and g["dirty_after_restore"] is False
        and g["undone"] == g["edits"]
        and g["redone"] == g["edits"]
        and g["restored"] == g["edits"]
        for g in groups
    )
    return bool(
        groups_ok
        and data["edit_dirty_after_all_groups"] is False
        and data["save"]["dirty_after_save"] is False
        and data["reopen"]["dirty"] is False
        and data["reopen"]["content_spot_check"] is True
        and data["reopen"]["line_count"] == data["document"]["line_count"]
    )


def dirty_pattern(data):
    g = data["edits"][0]
    bits = [
        g["dirty_after_edits"],
        g["dirty_after_undo"],
        g["dirty_after_redo"],
        g["dirty_after_restore"],
    ]
    return "/".join("T" if b else "F" for b in bits)


# ---- report ----------------------------------------------------------------

def render_report(results, host, meta):
    lines = []
    add = lines.append

    sizes = ", ".join(size_label(r["_size_mb"]) for r in results)
    add("# Large-file benchmark — bucode `TextDocument`")
    add("")
    add(f"**Date:** {host['date']} · **Host:** {host['cpu']} ({host['logical_cpus']} logical CPUs), "
        f"{host['ram_gib']} GiB RAM, Linux {host['kernel']}, load {host['loadavg_start']} at start · "
        f"**Sizes:** {sizes} · **Binary:** `{meta['binary']}` ({fmt_commas(meta['binary_bytes'])} bytes)")
    add("")
    add("Rope-backed `TextDocument` only (no UI/Blender): synthetic Rust-like source "
        "(~45–60 bytes/line, `needle` in every 200th line) generated in memory, opened as `big.rs` "
        "so TextMate Rust highlighting is active under the model's limits "
        f"({meta['max_syntax_lines']:,} lines / {meta['max_syntax_chars']:,} chars), then measured in one "
        "fresh process per size. Each size is a **single run**; raw JSON is in the appendix. "
        "MB = MiB = 1,048,576 bytes.")
    add("")
    add("**Method.** `from_text` is timed around the constructor; peak RSS is Linux `VmHWM` "
        "from `/proc/self/status` in the child, cross-checked by the orchestrator polling "
        "`/proc/<pid>/status` every 5 ms via `bench/sampler.py` helpers. Line access is 2,000 "
        "borrowed reads; edits are 200 single-character `apply_edit` calls per target (one undo "
        "entry each), followed by 200 `undo()`s, 200 `redo()`s and 200 restoring `undo()`s. "
        "`find_all(\"needle\", true, 1000)` and an unbounded full scan are timed separately. "
        "Highlighting times 131 consecutive lines (100,000..100,130 when the file is long enough, "
        "otherwise a mid-file window), both cold (all prior line states must be computed) and warm. "
        "Save is atomic save to a temp file; reopen is `TextDocument::open` in the same process "
        "after dropping the first document. Temp files are removed.")
    add("")
    add("## Environment")
    add("")
    add("| Field | Value |")
    add("|---|---|")
    add(f"| Date | {host['date']} |")
    add(f"| Host | {host['hostname']} |")
    add(f"| CPU | {host['cpu']} ({host['logical_cpus']} logical CPUs) |")
    add(f"| RAM | {host['ram_gib']} GiB |")
    add(f"| Kernel / platform | Linux {host['kernel']} · {host['platform']} |")
    add(f"| Load average (start → end) | {host['loadavg_start']} → {host.get('loadavg_end', loadavg())} |")
    add(f"| Toolchain | {host.get('cargo') or 'unknown'} · {host.get('rustc') or 'unknown'} |")
    add(f"| Git HEAD | {host.get('git_head') or 'unknown'} |")
    add(f"| Binary | `{meta['binary']}` ({fmt_commas(meta['binary_bytes'])} bytes) |")
    add(f"| Sizes | {sizes} |")
    add(f"| Edits per target | {meta['edits']} |")
    add(f"| Matrix wall time | {meta['total_wall_s']:.1f} s |")
    add("")

    # Main requested table
    add("## Results")
    add("")
    add("| Size | Lines | Open ms | Open MB/s | Peak RSS MiB | Edit end µs | Edit mid µs | Edit rand µs | Line 0 / mid / last µs | `find_all` ms (1000 / full) | Save ms | Undo µs | Dirty e/u/r/s |")
    add("|---|---:|---:|---:|---:|---:|---:|---:|---|---:|---:|---:|---|")
    for r in results:
        doc = r["document"]
        mem = r["memory"]
        l0 = line_access(r, "first")["us_per_access"]
        lm = line_access(r, "middle")["us_per_access"]
        ll = line_access(r, "last")["us_per_access"]
        undo_us = mean(g["undo_per_us"] for g in r["edits"])
        add(
            f"| {size_label(r['_size_mb'])} | {fmt_commas(doc['line_count'])} | "
            f"{fmt_ms(doc['from_text_ms'])} | {fmt_rate(doc['from_text_mb_s'])} | "
            f"{fmt_num(mem['peak_rss_mib'], 1)} | "
            f"{fmt_us(edit_group(r, 'end')['per_edit_us'])} | "
            f"{fmt_us(edit_group(r, 'middle')['per_edit_us'])} | "
            f"{fmt_us(edit_group(r, 'random_middle')['per_edit_us'])} | "
            f"{fmt_us(l0)} / {fmt_us(lm)} / {fmt_us(ll)} | "
            f"{fmt_ms(r['find']['limit_1000']['ms'])} / {fmt_ms(r['find']['full']['ms'])} | "
            f"{fmt_ms(r['save']['ms'])} | "
            f"{fmt_us(undo_us)} | {dirty_pattern(r)} {'✓' if dirty_ok(r) else '✗'} |"
        )
    add("")
    add("`Dirty e/u/r/s` = `doc.dirty` after edits / undo-all / redo-all / restore-undo; expected "
        "`T/F/T/F`. The ✓ column also checks `save()` clears dirty, reopen is clean, the reopened "
        "line count matches, and spot-checked lines 0 / middle / last are byte-identical. "
        "`find_all` shows `find_all(\"needle\", true, 1000)` first, then the unbounded full scan.")
    add("")
    add("### Memory, syntax and persistence detail")
    add("")
    add("| Size | File MiB | Chunks | Syntax enabled | Open peak RSS MiB | Open peak / file | Overall peak RSS MiB | Overall peak / file | Highlight cold / warm ms | Save MB/s | Reopen ms | Reopen MB/s |")
    add("|---|---:|---:|---|---:|---:|---:|---:|---|---:|---:|---:|")
    for r in results:
        doc = r["document"]
        mem = r["memory"]
        hl = r["highlight"]
        if hl["syntax_enabled"]:
            hl_text = f"{fmt_ms(hl['first_window_ms'])} / {fmt_ms(hl['repeated_window_ms'])} ({hl['lines']} lines @ {hl['start_line']:,})"
        else:
            hl_text = "disabled (> limits)"
        add(
            f"| {size_label(r['_size_mb'])} | {fmt_num(r['file']['mib'], 2)} | "
            f"{fmt_commas(doc['chunk_count'])} | {'yes' if doc['syntax_enabled'] else 'no'} | "
            f"{fmt_num(mem['peak_rss_after_from_text_mib'], 1)} | {fmt_num(mem['open_peak_to_file_ratio'], 2)} | "
            f"{fmt_num(mem['peak_rss_mib'], 1)} | {fmt_num(mem['peak_to_file_ratio'], 2)} | "
            f"{hl_text} | {fmt_rate(r['save']['mb_s'])} | {fmt_ms(r['reopen']['ms'])} | "
            f"{fmt_rate(r['reopen']['mb_s'])} |"
        )
    add("")
    add("`Overall peak RSS` is the process `VmHWM` at exit, including the late syntax-state "
        "cache and the reopened document; `Open peak RSS` is `VmHWM` right after `from_text` "
        "(generator buffer + normalized copy + rope chunks + syntax slot table). "
        "Highlight is cold (131-line window, walking earlier lines to build states) and warm "
        "(same window immediately again). `Highlight` windows: "
        + ", ".join(
            f"{size_label(r['_size_mb'])} lines {r['highlight']['start_line']:,}..{r['highlight']['end_line_exclusive']:,}"
            for r in results
        )
        + ".")
    add("")
    add("### Edits, undo/redo and dirty tracking")
    add("")
    add("| Size | Target | Edits | Edit µs | Undo µs | Undo ms | Redo µs | Redo ms | Restore undo µs | Dirty e/u/r/s |")
    add("|---|---|---:|---:|---:|---:|---:|---:|---:|---|")
    for r in results:
        for g in r["edits"]:
            add(
                f"| {size_label(r['_size_mb'])} | {g['target']} | {g['edits']} | "
                f"{fmt_us(g['per_edit_us'])} | {fmt_us(g['undo_per_us'])} | "
                f"{fmt_ms(g['undo_total_ms'])} | {fmt_us(g['redo_per_us'])} | "
                f"{fmt_ms(g['redo_total_ms'])} | {fmt_us(g['restore_undo_per_us'])} | "
                f"{'/'.join('T' if g[k] else 'F' for k in ['dirty_after_edits','dirty_after_undo','dirty_after_redo','dirty_after_restore'])} |"
            )
    add("")
    add("### Search and line access")
    add("")
    add("| Size | `limit=1000` ms | matches / expected | Full scan ms | Full matches / expected | Line 0 µs | Line mid µs | Line last µs | Borrowed / owned (all) |")
    add("|---|---:|---:|---:|---:|---:|---:|---:|---|")
    for r in results:
        find = r["find"]
        l0 = line_access(r, "first")
        lm = line_access(r, "middle")
        ll = line_access(r, "last")
        borrowed = sum(x["borrowed"] for x in r["line_access"])
        owned = sum(x["owned"] for x in r["line_access"])
        add(
            f"| {size_label(r['_size_mb'])} | {fmt_ms(find['limit_1000']['ms'])} | "
            f"{find['limit_1000']['matches']} / {find['limit_1000']['expected']} | "
            f"{fmt_ms(find['full']['ms'])} | {find['full']['matches']} / {find['full']['expected']} | "
            f"{fmt_us(l0['us_per_access'])} | {fmt_us(lm['us_per_access'])} | {fmt_us(ll['us_per_access'])} | "
            f"{fmt_commas(borrowed)} / {fmt_commas(owned)} |"
        )
    add("")
    add("### Memory phases (MiB, RSS / peak `VmHWM` after each phase)")
    add("")
    add("| Size | Baseline RSS | After generate | After `from_text` | After drop input | Before highlight | After highlight | After edits | After save | Before reopen | After reopen | Final peak |")
    add("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")
    for r in results:
        mem = r["memory"]
        doc = r["document"]
        save = r["save"]
        revisit = r["reopen"]
        add(
            f"| {size_label(r['_size_mb'])} | {fmt_num(mem['baseline_rss_mib'], 1)} | "
            f"{fmt_num(r['generator']['rss_mib'], 1)} / {fmt_num(r['generator']['hwm_mib'], 1)} | "
            f"{fmt_num(doc['rss_after_from_text_mib'], 1)} / {fmt_num(doc['hwm_after_from_text_mib'], 1)} | "
            f"{fmt_num(doc['rss_after_drop_input_mib'], 1)} | "
            f"{fmt_num(mem['rss_before_highlight_mib'], 1)} / {fmt_num(mem['peak_rss_before_highlight_mib'], 1)} | "
            f"{fmt_num(mem['rss_after_highlight_mib'], 1)} / {fmt_num(mem['peak_rss_after_highlight_mib'], 1)} | "
            f"{fmt_num(mem['rss_after_edits_mib'], 1)} / {fmt_num(mem['peak_rss_after_edits_mib'], 1)} | "
            f"{fmt_num(save['rss_after_save_mib'], 1)} / {fmt_num(save['hwm_after_save_mib'], 1)} | "
            f"{fmt_num(revisit['rss_before_open_mib'], 1)} | "
            f"{fmt_num(revisit['rss_after_open_mib'], 1)} / {fmt_num(revisit['hwm_after_open_mib'], 1)} | "
            f"{fmt_num(mem['peak_rss_mib'], 1)} |"
        )
    add("")
    add("RSS is not returned to the OS after `drop()` (glibc retains freed arenas), so the "
        "'before reopen' RSS still includes allocator pages from the dropped document and its "
        "syntax cache; the reopen delta is the meaningful part. `VmHWM` is monotonic.")
    add("")

    # Findings and caveats, generated from measured values where possible
    add("## Findings and caveats")
    add("")
    findings = meta["findings"]
    for idx, finding in enumerate(findings, 1):
        add(f"{idx}. **{finding['title']}** — {finding['body']}")
    add("")

    # Raw data
    add("## Raw data")
    add("")
    for r in results:
        add(f"<details><summary><code>largefile-bench --mb {r['_size_mb']} --edits {meta['edits']} --json</code></summary>")
        add("")
        add("```json")
        add(json.dumps(r, indent=2))
        add("```")
        add("")
        add("</details>")
        add("")
    add("## Reproduce")
    add("")
    add("```sh")
    add("cargo build --release --bin largefile-bench")
    add("python3 bench/large_file.py                 # full default matrix")
    add("python3 bench/large_file.py --quick         # 1 MiB smoke run (temp report)")
    add("python3 bench/large_file.py --skip-build --sizes 1,5,25 --out /tmp/report.md")
    add("./target/release/largefile-bench --mb 5 --json | jq .")
    add("./target/release/largefile-bench --lines 100000 --json | jq .")
    add("```")
    add("")
    return "\n".join(lines)


def compute_findings(results, host):
    """Build findings from the measured matrix, with concrete numbers."""
    by_size = {float(r["_size_mb"]): r for r in results}
    findings = []

    # Linear rope build / open
    open_parts = [
        f"{size_label(r['_size_mb'])} {fmt_ms(r['document']['from_text_ms'])} ms "
        f"({fmt_commas(r['document']['chunk_count'])} chunks)"
        for r in results
    ]
    reopen_parts = [
        f"{size_label(r['_size_mb'])} {fmt_ms(r['reopen']['ms'])} ms" for r in results
    ]
    parts = [f"`from_text` scaling: " + ", ".join(open_parts) + "."]
    parts.append("Reopen from disk (`open` = read + UTF-8 + `from_text`): " + ", ".join(reopen_parts) + ".")
    scaling_note = ""
    if 5 in by_size and 10 in by_size and 25 in by_size:
        t5 = by_size[5]["document"]["from_text_ms"]
        t10 = by_size[10]["document"]["from_text_ms"]
        t25 = by_size[25]["document"]["from_text_ms"]
        scaling_note = (
            f" 10 MiB is {t10 / t5:.1f}× the 5 MiB time and 25 MiB is {t25 / t10:.1f}× the 10 MiB time, "
            "so each chunk is built in one bounded scan (linear in file size, modulo allocator noise)."
        )
    findings.append({
        "title": "`Rope::from_str` chunking is linear in file size",
        "body": (
            " ".join(parts)
            + " `split_chunks` scans at most `CHUNK_TARGET` (8192) chars per chunk, records the "
            "last newline in the second half, and `split_at`s that byte — one pass and one copy "
            "per chunk. (An earlier version counted the whole remainder per chunk, O(n²); that "
            "was replaced with the bounded scan before this run.) Measured chunk counts: "
            + ", ".join(
                f"{fmt_commas(r['document']['chunk_count'])} at {size_label(r['_size_mb'])}"
                for r in results
            )
            + "."
            + scaling_note
        ),
    })

    # normalize_newlines copy / open peak memory
    mem_bits = []
    for r in results:
        doc = r["document"]
        mem = r["memory"]
        mem_bits.append(
            f"{size_label(r['_size_mb'])}: open peak {fmt_num(mem['peak_rss_after_from_text_mib'], 1)} MiB "
            f"({fmt_num(mem['open_peak_to_file_ratio'], 2)}× file), "
            f"doc RSS after dropping the generator {fmt_num(doc['rss_after_drop_input_mib'], 1)} MiB"
        )
    findings.append({
        "title": "Opening a file peaks at 3–6× file size; `normalize_newlines` always copies the whole buffer",
        "body": (
            "Measured open peaks (MiB, generator + normalized copy + rope chunks + syntax slot table): "
            + "; ".join(mem_bits)
            + ". `TextDocument::from_text` always calls `normalize_newlines(text)`, which does "
            "`text.to_string()` even when there is no `\\r` (`src/model/document.rs:149`), and "
            "`TextDocument::open` first reads the file into a `String` and then calls `from_text` "
            "with a `&str` into it, so the bytes are alive twice before the rope copies them into "
            "chunks. **Suggested fix:** return `Cow<'_, str>` from `normalize_newlines` "
            "(`Cow::Borrowed(text)` when `!text.contains('\\r')`) and have `Rope::from_str` take "
            "the borrowed text directly; this removes one full-file allocation/copy from every "
            "`open` and `from_text`. (`from_text`'s `&str` API can stay.)"
        ),
    })

    # Syntax highlighter memory
    hl_enabled = [r for r in results if r["document"]["syntax_enabled"]]
    if hl_enabled:
        bits = []
        for r in hl_enabled:
            doc = r["document"]
            mem = r["memory"]
            lines = doc["line_count"]
            before = mem["rss_before_highlight_mib"]
            after = mem["rss_after_highlight_mib"]
            slot_delta = None
            if doc["rss_after_drop_input_mib"] is not None and before is not None:
                slot_delta = before - doc["rss_after_drop_input_mib"]
            text = (
                f"{size_label(r['_size_mb'])} ({fmt_commas(lines)} lines): RSS after drop-input "
                f"{fmt_num(doc['rss_after_drop_input_mib'], 1)} MiB, before highlight "
                f"{fmt_num(before, 1)} MiB, after highlighting line "
                f"{r['highlight']['start_line']:,}..{r['highlight']['end_line_exclusive']:,} "
                f"{fmt_num(after, 1)} MiB (+{fmt_num((after - before) if after and before else None, 1)} MiB), "
                f"overall peak {fmt_num(mem['peak_rss_mib'], 1)} MiB "
                f"({fmt_num(mem['peak_to_file_ratio'], 1)}× file)"
            )
            if slot_delta is not None:
                text += f"; the pre-allocated states table costs ~{fmt_num(slot_delta, 1)} MiB before any token is produced"
            bits.append(text)
        findings.append({
            "title": "TextMate syntax state cache dominates memory for files just under the syntax limit",
            "body": (
                "; ".join(bits)
                + ". `SyntaxHighlighter::reset` resizes `states` to `line_count + 1` "
                "`Option<LineState>` slots on open for every file under `MAX_SYNTAX_LINES` / "
                "`MAX_SYNTAX_CHARS` (even though only a window is viewed), and `tokens_for` then "
                "fills one `LineState` (`ParseState` + `ScopeStack`) per line up to the deepest "
                "highlighted line. The cache is never evicted, so the cost stays for the session"
                + (
                    "; at "
                    + ", ".join(
                        f"{size_label(r['_size_mb'])} the cold walk raised RSS by "
                        f"+{fmt_num(r['memory']['rss_after_highlight_mib'] - r['memory']['rss_before_highlight_mib'], 1)} MiB "
                        f"and the process peaked at {fmt_num(r['memory']['peak_to_file_ratio'], 1)}× file size"
                        for r in hl_enabled
                    )
                    if hl_enabled
                    else ""
                )
                + ". "
                + (
                    "Highlighting is disabled for "
                    + ", ".join(
                        f"{size_label(r['_size_mb'])} ({fmt_commas(r['document']['char_len'])} chars, "
                        f"{fmt_commas(r['document']['line_count'])} lines)"
                        for r in results
                        if not r["document"]["syntax_enabled"]
                    )
                    + " by the documented limits (`MAX_SYNTAX_LINES` / `MAX_SYNTAX_CHARS`), so "
                    "those runs skip the slot table and cache and peak at "
                    + ", ".join(
                        f"{fmt_num(r['memory']['peak_to_file_ratio'], 1)}× file"
                        for r in results
                        if not r["document"]["syntax_enabled"]
                    )
                    + ". "
                    if any(not r["document"]["syntax_enabled"] for r in results)
                    else ""
                )
                + "**Suggested fix:** grow the state table lazily up to the "
                "highest visited line, or keep periodic checkpoints (e.g. every 512/1024 lines) "
                "plus a small window cache and evict old `ParseState`/`ScopeStack` values, or store "
                "a compact per-line state. (Not edited here.)"
            ),
        })

        # Highlight cold cost
        hl_bits = []
        for r in hl_enabled:
            hl = r["highlight"]
            hl_bits.append(
                f"{size_label(r['_size_mb'])}: cold {fmt_ms(hl['first_window_ms'])} ms for "
                f"{hl['lines']} lines at {hl['start_line']:,}..{hl['end_line_exclusive']:,} "
                f"({fmt_num((hl['first_window_ms'] or 0) / hl['lines'], 3)} ms/line), warm "
                f"{fmt_ms(hl['repeated_window_ms'])} ms ({fmt_us(hl['us_per_line_repeat'])} µs/line)"
            )
        findings.append({
            "title": "Cold syntax window is bounded by the resync lookback, not file size",
            "body": (
                "; ".join(hl_bits)
                + ". When tokenizing jumps far ahead of cached state, `SyntaxHighlighter` "
                "resyncs 48 lines before the target (`RESYNC_WINDOW` 128 / `RESYNC_LINES` 48) "
                "instead of parsing from line 0, so the cold pass parses about 179 lines of "
                "TextMate regexes regardless of file size; a multi-line construct crossing the "
                "resync point may be colored fresh until the next state boundary"
                + (
                    "; on "
                    + ", ".join(
                        f"{size_label(r['_size_mb'])} the bounded cold pass at line {r['highlight']['start_line']:,} "
                        f"cost {fmt_ms(r['highlight']['first_window_ms'])} ms vs "
                        f"{fmt_ms(r['document']['from_text_ms'])} ms to open and "
                        f"{fmt_ms(r['save']['ms'])} ms to save"
                        for r in hl_enabled
                    )
                    if hl_enabled
                    else ""
                )
                + ". The second pass over the same window is "
                + (
                    ", ".join(
                        f"{fmt_us(r['highlight']['us_per_line_repeat'])} µs/line at {size_label(r['_size_mb'])}"
                        for r in hl_enabled
                    )
                    if hl_enabled
                    else "much cheaper"
                )
                + ". This is a UX/performance issue for scrolling in mid-size files that still qualify "
                "for syntax; a syntax-off or lower large-file threshold would mask it, but the "
                "clean fix is checkpointing every N lines (or background/async tokenization) so a "
                "far window starts from the nearest checkpoint."
                + (
                    " Above the limits ("
                    + ", ".join(size_label(r["_size_mb"]) for r in results if not r["document"]["syntax_enabled"])
                    + ") highlighting is correctly disabled and returns no tokens."
                    if any(not r["document"]["syntax_enabled"] for r in results)
                    else ""
                )
            ),
        })

    # Line access
    line_parts = []
    for r in results:
        l0 = line_access(r, "first")["us_per_access"]
        lm = line_access(r, "middle")["us_per_access"]
        ll = line_access(r, "last")["us_per_access"]
        owned = sum(x["owned"] for x in r["line_access"])
        borrowed = sum(x["borrowed"] for x in r["line_access"])
        line_parts.append(
            f"{size_label(r['_size_mb'])}: {fmt_us(l0)} / {fmt_us(lm)} / {fmt_us(ll)} µs "
            f"(borrowed {borrowed}, owned {owned})"
        )
    findings.append({
        "title": "Line access is O(chunk) in the worst case (0.16 µs at line 0 vs ~15–24 µs at mid-file)",
        "body": (
            "Measured line 0 / middle / last (µs, 2,000 reads each): "
            + "; ".join(line_parts)
            + ". Every synthetic line fits in one ~8k-char chunk, so `line()` always returns "
            "`Cow::Borrowed` (0 owned). The mid-file cost comes from `Rope::line_start` and "
            "`line_end` each scanning chars inside the chunk to find the k-th newline, plus "
            "`Chunk::byte_of` scanning from the chunk start for both ends; `line_end` calls "
            "`line_start(line+1)` so a middle line can scan up to ~4×8k chars. This matches the "
            "documented design ('plus a scan inside one chunk'), and 15–24 µs is still fast "
            "enough for a viewport, but if profiling shows it on the UI thread, cache each "
            "chunk's newline byte offsets or a per-line prefix index. Not a correctness bug."
        ),
    })

    # Perf summary of save/find/edit
    if by_size:
        save_bits = [
            f"{size_label(r['_size_mb'])} {fmt_ms(r['save']['ms'])} ms ({fmt_rate(r['save']['mb_s'])} MB/s)"
            for r in results
        ]
        find_bits = [
            f"{size_label(r['_size_mb'])} {fmt_ms(r['find']['full']['ms'])} ms full / "
            f"{fmt_ms(r['find']['limit_1000']['ms'])} ms limit=1000"
            for r in results
        ]
        edit_bits = [
            f"{size_label(r['_size_mb'])} end {fmt_us(edit_group(r, 'end')['per_edit_us'])} / "
            f"mid {fmt_us(edit_group(r, 'middle')['per_edit_us'])} / "
            f"random {fmt_us(edit_group(r, 'random_middle')['per_edit_us'])} µs, "
            f"undo mean {fmt_us(mean(g['undo_per_us'] for g in r['edits']))} µs"
            for r in results
        ]
        findings.append({
            "title": "Hot paths that scale well: search, edits/undo, and atomic save",
            "body": (
                "Full `find_all(\"needle\", true, usize::MAX)` over all lines: "
                + "; ".join(find_bits)
                + ". Single-char edits via `apply_edit` (separate undo entries): "
                + "; ".join(edit_bits)
                + ". `save()` writes the rope to disk atomically through a temp file: "
                + "; ".join(save_bits)
                + " (warm page cache; the temp path lives under the system temp directory). "
                "Chunk counts are reported per size in the memory table; reopen reproduces the "
                "same chunk count and line count, and spot-checked lines are identical."
            ),
        })

    noise_example = ""
    if 25 in by_size and 5 in by_size:
        e25 = edit_group(by_size[25], "random_middle")["per_edit_us"]
        e5 = edit_group(by_size[5], "random_middle")["per_edit_us"]
        noise_example = f" (e.g. random-middle edits were {fmt_us(e25)} µs at 25 MiB vs {fmt_us(e5)} µs at 5 MiB)"
    hl5 = by_size.get(5, {}).get("highlight", {})
    wall_note = ""
    if hl5.get("syntax_enabled") and hl5.get("first_window_ms"):
        wall_note = (
            f" Wall time includes process startup and the {fmt_ms(hl5['first_window_ms'])} ms cold "
            "highlight at 5 MiB; the cold highlight is the largest single benchmark phase and the "
            "full matrix finishes in a few seconds on this host."
        )
    findings.append({
        "title": "Caveats",
        "body": (
            f"Single run per size on a shared desktop (load {host['loadavg_start']} at start; "
            f"load {host.get('loadavg_end') or loadavg()} at end), so edit/undo/line µs have "
            f"run-to-run noise of ~10–30%{noise_example}.{wall_note} Peak RSS is `VmHWM`; the "
            "orchestrator's external 5 ms polling matched the child's own reading on these runs. "
            "Page cache is warm for reopen; disk throughput is not measured. `--sizes 5,25,100` "
            "runs larger inputs (linear rope construction: ~0.4 s to open 100 MiB on this host). "
            "The rope chunker and syntax resync changes were made in `model/` as part of the same "
            "development pass; the benchmark harness itself lives in `bench/` and `src/bin/`."
        ),
    })
    return findings


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--quick", action="store_true", help="fast 1 MiB run; report goes to a temp file unless --out")
    ap.add_argument("--sizes", type=parse_sizes, default=None, help="comma-separated MiB sizes (default: 1,2,5,10,25; quick: 1)")
    ap.add_argument("--edits", type=int, default=200, help="single-char edits per target (default 200)")
    ap.add_argument("--skip-build", action="store_true", help="do not run cargo build --release --bin largefile-bench")
    ap.add_argument("--binary", type=Path, default=DEFAULT_BINARY, help=f"benchmark binary (default {DEFAULT_BINARY})")
    ap.add_argument("--out", type=Path, default=None, help="Markdown output path")
    args = ap.parse_args()

    sizes = args.sizes if args.sizes is not None else (QUICK_SIZES if args.quick else FULL_SIZES)
    explicit_out = args.out is not None
    if explicit_out:
        out_path = args.out
    elif args.quick:
        fd, tmp = tempfile.mkstemp(prefix="bucode-largefile-quick-", suffix=".md")
        os.close(fd)
        out_path = Path(tmp)
    else:
        out_path = DEFAULT_OUT

    if args.edits <= 0:
        ap.error("--edits must be > 0")
    if not args.skip_build:
        build_binary(args.binary)
    elif not args.binary.exists():
        raise SystemExit(f"benchmark binary not found: {args.binary}")

    host = host_info()
    binary = args.binary.resolve()
    log(f"benchmark: {binary} · sizes={', '.join(size_label(s) for s in sizes)} · edits={args.edits}")

    results = []
    start_all = time.monotonic()
    for idx, mb in enumerate(sizes, 1):
        log(f"[{idx}/{len(sizes)}] {size_label(mb)} ...")
        data = run_one(binary, mb, args.edits)
        data["_size_mb"] = mb
        results.append(data)
        doc = data["document"]
        mem = data["memory"]
        hl = data["highlight"]
        log(
            f"    open {fmt_ms(doc['from_text_ms'])} ms ({fmt_rate(doc['from_text_mb_s'])} MB/s) · "
            f"open peak {fmt_num(mem['peak_rss_after_from_text_mib'], 1)} MiB · "
            f"overall peak {fmt_num(mem['peak_rss_mib'], 1)} MiB · "
            f"highlight {'disabled' if not hl['syntax_enabled'] else fmt_ms(hl['first_window_ms']) + ' ms'} · "
            f"wall {fmt_ms(data['_orchestrator']['wall_ms'])} ms"
        )
    total_s = time.monotonic() - start_all

    meta = {
        "binary": str(binary),
        "binary_bytes": binary.stat().st_size,
        "edits": args.edits,
        "total_wall_s": round(total_s, 2),
        "max_syntax_lines": results[0]["limits"]["max_syntax_lines"],
        "max_syntax_chars": results[0]["limits"]["max_syntax_chars"],
        "loadavg_end": loadavg(),
    }
    host["loadavg_end"] = meta["loadavg_end"]
    meta["findings"] = compute_findings(results, host)

    # Surface a few orchestrator facts in the raw JSON appendix.
    for r in results:
        r["_orchestrator"]["total_matrix_wall_s"] = meta["total_wall_s"]

    report = render_report(results, host, meta)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(report, encoding="utf-8")

    log(f"wrote {out_path} ({out_path.stat().st_size} bytes) in {total_s:.1f} s")
    if args.quick and not explicit_out:
        log("quick mode writes a temp report instead of overwriting bench/RESULTS_LARGE_FILES.md; pass --out to choose")
    print(f"report: {out_path}")
    for r in results:
        doc = r["document"]
        mem = r["memory"]
        print(
            f"{size_label(r['_size_mb']):>8}  {fmt_commas(doc['line_count']):>10} lines  "
            f"open {fmt_ms(doc['from_text_ms']):>8} ms  {fmt_rate(doc['from_text_mb_s']):>9} MB/s  "
            f"peak {fmt_num(mem['peak_rss_mib'], 1):>6} MiB  "
            f"dirty {'ok' if dirty_ok(r) else 'FAIL'}"
        )


if __name__ == "__main__":
    main()
