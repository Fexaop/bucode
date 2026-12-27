#!/usr/bin/env python3
"""Render benchmark medians as a dark horizontal bar chart (SVG).

Reads the raw TSV written by bench.py (including its appended `# medians`
section) and emits a standalone SVG with grouped bars per metric.

The bars use an "Apple scale" (log-ratio) instead of a linear axis: the
smallest positive value of each metric gets a short baseline bar, and every
+10% step in the value doubles the bar length:

    length(v) = BASE_PX * (1 + ln(v / min_positive) / ln(1.1))

so a 10% difference is as visually prominent as a 2x difference on a linear
chart, without a 50x memory ratio completely hiding the startup bars.
"""

import argparse
import html
import json
import math
import os
import statistics
import sys

BASE_PX = 12.0
MAX_BAR_PX = 600.0

APP_ORDER = ("bucode", "rscode", "vscode", "zed")
APP_COLORS = {
    "bucode": "#8b7cf6",
    "rscode": "#2fb392",
    "vscode": "#c9a227",
    "zed": "#e06c75",
}
APP_FALLBACK = {
    "bucode": "bucode",
    "rscode": "rscode",
    "vscode": "VS Code",
    "zed": "Zed",
}

DEFAULT_METRICS = [
    ("window_s", "First window (s)", "time"),
    ("ready_s", "Ready (s)", "time"),
    ("cpu_s", "CPU to ready (s)", "time"),
    ("quit_s", "Quit (s)", "time"),
    ("idle_pct", "Idle CPU (%)", "percent"),
    ("peak_rss_mib", "Peak RSS (MiB)", "int"),
    ("pss_mib", "PSS at idle (MiB)", "int"),
    ("processes", "Processes", "int"),
    ("watches", "watches", "int"),
]

EXTRA_METRICS = [
    ("extension_s", "Extension first answer (s)", "time"),
    ("peak_anonymous_mib", "Peak anonymous (MiB)", "int"),
    ("process_peaks_rss_mib", "Sum of process peak RSS (MiB)", "int"),
    ("agenthost_pss_mib", "Agent host PSS (MiB)", "int"),
    ("core_pss_mib", "PSS excluding agent host (MiB)", "int"),
    ("anonymous_mib", "Anonymous at idle (MiB)", "int"),
    ("rss_mib", "RSS at idle (MiB)", "int"),
    ("main_pss_mib", "Main process PSS (MiB)", "int"),
    ("largest_process_pss_mib", "Largest process PSS (MiB)", "int"),
    ("exthost_pss_mib", "Extension host PSS (MiB)", "int"),
    ("threads", "Threads", "int"),
    ("fds", "Open file descriptors", "int"),
    ("min_ms", "Min (ms)", "time"),
    ("median_ms", "Median (ms)", "time"),
    ("mean_ms", "Mean (ms)", "time"),
    ("p90_ms", "p90 (ms)", "time"),
    ("p95_ms", "p95 (ms)", "time"),
    ("p99_ms", "p99 (ms)", "time"),
    ("max_ms", "Max (ms)", "time"),
    ("stdev_ms", "Std dev (ms)", "time"),
    ("keys", "Key presses sampled", "int"),
    ("scrolls", "Wheel notches sampled", "int"),
]

FONT = "Inter, 'Segoe UI', system-ui, sans-serif"


def read_tsv(path, scenario=None):
    rows = []
    medians = {}
    in_medians = False
    scenario_summary = False
    saw_scenario_summary = False
    with open(path, encoding="utf-8") as handle:
        lines = handle.read().splitlines()
    for line in lines:
        if not line.strip():
            continue
        if line.startswith("# medians"):
            in_medians = True
            continue
        if line.startswith("# summary"):
            in_medians = True
            if "scenario" in line:
                scenario_summary = True
                saw_scenario_summary = True
            continue
        if in_medians:
            if line.startswith("#") or line.startswith("app\t"):
                continue
            parts = line.split("\t")
            if scenario_summary and len(parts) >= 4:
                app, row_scenario, metric, value = parts[0], parts[1], parts[2], parts[3]
                if scenario is not None and row_scenario != scenario:
                    continue
                try:
                    medians[(app, metric)] = float(value)
                except ValueError:
                    pass
                continue
            if len(parts) >= 3:
                try:
                    medians[(parts[0], parts[1])] = float(parts[2])
                except ValueError:
                    pass
            continue
        if line.startswith("#") or line.startswith("app\t"):
            continue
        rows.append(line)
    if saw_scenario_summary and scenario is None:
        raise SystemExit(f"{path}: pass --scenario to select one of the scenario summaries")
    if medians:
        return medians
    # Fallback: recompute medians from the raw rows (same columns as bench.py).
    header = None
    with open(path, encoding="utf-8") as handle:
        for line in handle:
            if line.startswith("app\t"):
                header = line.rstrip("\n").split("\t")
                break
    if not header:
        return medians
    buckets = {}
    for line in rows:
        parts = line.split("\t")
        if len(parts) < len(header):
            parts += [""] * (len(header) - len(parts))
        row = dict(zip(header, parts))
        app = row.get("app")
        long_run = row.get("long") == "1"
        for key, _label, _kind in DEFAULT_METRICS:
            if key in ("peak_rss_mib", "pss_mib", "idle_pct", "processes", "watches") and not long_run:
                continue
            try:
                value = float(row.get(key, ""))
            except ValueError:
                continue
            buckets.setdefault((app, key), []).append(value)
    for key, values in buckets.items():
        medians[key] = statistics.median(values)
    return medians


def load_labels(meta_path):
    labels = dict(APP_FALLBACK)
    if not meta_path or not os.path.exists(meta_path):
        return labels
    try:
        with open(meta_path, encoding="utf-8") as handle:
            meta = json.load(handle)
    except (OSError, ValueError):
        return labels
    apps = meta.get("apps") or {}
    for app, info in apps.items():
        version = str(info.get("version", "")).strip()
        if not version:
            continue
        if app == "bucode":
            labels[app] = version if version.startswith("bucode") else f"bucode {version}"
        elif app == "rscode":
            labels[app] = f"rscode {version}"
        elif app == "vscode":
            labels[app] = version if version.startswith("VS Code") else f"VS Code {version}"
        elif app == "zed":
            labels[app] = version if version.startswith("Zed") else f"Zed {version}"
    return labels


def fmt_value(value, kind):
    if kind == "int":
        return f"{int(round(value)):,}"
    if kind == "percent":
        if abs(value) < 1e-9:
            return "0.0"
        return f"{value:.2f}".rstrip("0").rstrip(".")
    if value >= 10:
        return f"{value:.1f}"
    return f"{value:.2f}"


def bar_length(value, minimum):
    if value <= 0 or minimum <= 0:
        return 0.0
    ratio = value / minimum
    if ratio <= 1.0:
        return BASE_PX
    length = BASE_PX * (1.0 + math.log(ratio) / math.log(1.1))
    return min(MAX_BAR_PX, length)


def render_svg(medians, labels, metrics, title, subtitle):
    apps = [app for app in APP_ORDER if any((app, key) in medians for key, _l, _k in metrics)]
    for app in sorted({a for (a, _k) in medians}):
        if app not in apps:
            apps.append(app)
    if not apps:
        raise SystemExit("no benchmark medians found")

    width = 860
    max_label = max((len(label) for _key, label, _kind in metrics), default=16)
    left = max(168, min(330, int(max_label * 7.0) + 30))
    right_pad = 74
    bar_h = 12
    bar_gap = 3
    row_gap = 26
    header_h = 86
    row_h = len(apps) * (bar_h + bar_gap) + row_gap
    footer_h = 38
    height = header_h + len(metrics) * row_h + footer_h

    parts = []
    parts.append(
        f'<svg xmlns="http://www.w3.org/2000/svg" width="{width}" height="{height}" '
        f'viewBox="0 0 {width} {height}" role="img" aria-label="{html.escape(title)}">'
    )
    parts.append(
        f'<rect width="{width}" height="{height}" fill="#1d1d2b"/>'
        f'<rect x="0.5" y="0.5" width="{width - 1}" height="{height - 1}" '
        f'fill="none" stroke="#303045"/>'
    )
    parts.append(
        f'<text x="22" y="27" fill="#ececf5" font-family="{FONT}" font-size="15" '
        f'font-weight="600">{html.escape(title)}</text>'
    )
    parts.append(
        f'<text x="22" y="46" fill="#9a9ab4" font-family="{FONT}" font-size="10.5">'
        f'{html.escape(subtitle)}</text>'
    )

    # Legend, on its own row under the subtitle so long titles never collide.
    lx = width - 26
    for app in reversed(apps):
        name = labels.get(app, app)
        text_w = max(60, int(len(name) * 6.4))
        lx -= text_w
        parts.append(
            f'<circle cx="{lx - 12}" cy="65" r="4.2" fill="{APP_COLORS.get(app, "#999999")}"/>'
        )
        parts.append(
            f'<text x="{lx}" y="69" fill="#d6d6e4" font-family="{FONT}" font-size="11">'
            f'{html.escape(name)}</text>'
        )
        lx -= 20

    baseline_x = left
    plot_w = width - left - right_pad
    y = header_h
    for key, label, kind in metrics:
        values = {app: medians.get((app, key)) for app in apps}
        present = [v for v in values.values() if v is not None]
        if not present:
            continue
        positive = [v for v in present if v > 0]
        minimum = min(positive) if positive else 0.0
        # Row label and faint separator.
        parts.append(
            f'<text x="22" y="{y + 15}" fill="#c9c9da" font-family="{FONT}" font-size="12.5">'
            f'{html.escape(label)}</text>'
        )
        if y > header_h:
            parts.append(
                f'<line x1="22" y1="{y - 12}" x2="{width - 22}" y2="{y - 12}" '
                f'stroke="#2b2b3d" stroke-width="1"/>'
            )
        parts.append(
            f'<line x1="{baseline_x}" y1="{y - 2}" x2="{baseline_x}" '
            f'y2="{y + len(apps) * (bar_h + bar_gap) + 2}" stroke="#3a3a52" stroke-width="1"/>'
        )
        for i, app in enumerate(apps):
            value = values.get(app)
            by = y + i * (bar_h + bar_gap)
            color = APP_COLORS.get(app, "#999999")
            if value is None:
                parts.append(
                    f'<text x="{left + 6}" y="{by + bar_h - 1}" fill="#6e6e86" '
                    f'font-family="{FONT}" font-size="10">n/a</text>'
                )
                continue
            length = bar_length(value, minimum)
            radius = min(3.0, max(0.0, length / 2.0))
            if length > 0:
                parts.append(
                    f'<rect x="{left}" y="{by}" width="{length:.2f}" height="{bar_h}" '
                    f'rx="{radius:.2f}" fill="{color}"/>'
                )
            value_text = fmt_value(value, kind)
            tx = left + length + (6 if length > 0 else 4)
            parts.append(
                f'<text x="{tx:.2f}" y="{by + bar_h - 1}" fill="#bdbdd0" '
                f'font-family="{FONT}" font-size="10.5">{html.escape(value_text)}</text>'
            )
        y += row_h

    parts.append(
        f'<text x="22" y="{height - 16}" fill="#81819b" font-family="{FONT}" font-size="10">'
        f'Apple scale (log ratio): +10% = 2× bar length; bar = 12px · (1 + ln(v/min) / ln 1.1), '
        f'same 12px baseline grid for every metric.</text>'
    )
    parts.append("</svg>")
    return "\n".join(parts) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tsv", nargs="?", default=os.path.join(os.path.dirname(__file__), "results", "2026-12-25.tsv"))
    parser.add_argument("-o", "--out", help="Output SVG (default: <tsv>.svg)")
    parser.add_argument("--meta", help="Metadata JSON (default: <tsv stem>.meta.json if present)")
    parser.add_argument("--title", default="bucode vs rscode vs VS Code vs Zed")
    parser.add_argument(
        "--subtitle",
        default="Median times, memory and process counts from the matched benchmark run",
    )
    parser.add_argument(
        "--metrics",
        default=",".join(key for key, _l, _k in DEFAULT_METRICS),
        help="Comma-separated metric keys from the TSV",
    )
    parser.add_argument("--scenario", help="Scenario to plot from an openfile TSV summary")
    parser.add_argument("--labels", default="", help="Comma-separated metric=Label overrides")
    args = parser.parse_args()

    medians = read_tsv(args.tsv, scenario=args.scenario)
    meta_path = args.meta
    if not meta_path:
        stem = args.tsv
        if stem.endswith(".tsv"):
            stem = stem[:-4]
        candidate = f"{stem}.meta.json"
        if os.path.exists(candidate):
            meta_path = candidate
    labels = load_labels(meta_path)
    known = {key: (label, kind) for key, label, kind in DEFAULT_METRICS + EXTRA_METRICS}
    label_overrides = {}
    for part in args.labels.split(","):
        if "=" in part:
            key, label = part.split("=", 1)
            label_overrides[key.strip()] = label.strip()
    metrics = []
    for key in [part.strip() for part in args.metrics.split(",") if part.strip()]:
        if key in known:
            label, kind = known[key]
            metrics.append((key, label_overrides.get(key, label), kind))
        else:
            metrics.append((key, label_overrides.get(key, key), "time"))
    svg = render_svg(medians, labels, metrics, args.title, args.subtitle)
    out = args.out or (args.tsv[:-4] + ".svg" if args.tsv.endswith(".tsv") else args.tsv + ".svg")
    with open(out, "w", encoding="utf-8") as handle:
        handle.write(svg)
    print(f"wrote {out}")


if __name__ == "__main__":
    main()
