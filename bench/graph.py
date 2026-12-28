#!/usr/bin/env python3
"""Render benchmark medians as a logo-coloured doodle bar chart (SVG).

Reads the raw TSV written by bench.py (including its appended `# medians`
section) and emits a standalone SVG with grouped wobbly, marker-scribbled bars
per metric in the bucode logo purple and its complementary greens.

The bars use an "Apple scale" (log-ratio) instead of a linear axis: the
smallest positive value of each metric gets a short baseline bar, and every
+10% step in the value doubles the bar length:

    length(v) = BASE_PX * (1 + ln(v / min_positive) / ln(1.1))

so a 10% difference is as visually prominent as a 2x difference on a linear
chart, without a 50x memory ratio completely hiding the startup bars.
"""

import argparse
import hashlib
import html
import json
import math
import os
import random
import statistics
import sys

BASE_PX = 12.0
MAX_BAR_PX = 600.0

# Palette derived from docs/branding/bucode-icon.svg: the logo runs from
# #E7A8FF through #BC13FE to #7409C9 on #0A0A0A. Competitor colors use the
# complement of those logo purples so the bucode bars match the brand and the
# rest of the chart sits on the opposite side of the color wheel.
LOGO_LIGHT = "#E7A8FF"
LOGO_PRIMARY = "#BC13FE"
LOGO_DARK = "#7409C9"
LOGO_BG = "#0A0A0A"
LOGO_BORDER = "#262626"

APP_ORDER = ("bucode", "rscode", "vscode", "zed")
APP_COLORS = {
    "bucode": LOGO_PRIMARY,
    "rscode": "#43EC01",  # RGB complement of LOGO_PRIMARY
    "vscode": LOGO_LIGHT,
    "zed": "#8BF636",  # RGB complement of LOGO_DARK
}
TEXT_COLOR = "#F5F5F5"
SUBTITLE_COLOR = "#A6A6A6"
LEGEND_COLOR = "#E6E6E6"
LABEL_COLOR = "#D4D4D4"
VALUE_COLOR = "#C4C4C4"
GRID_COLOR = "#1E1E1E"
BASELINE_COLOR = "#343434"
FOOTER_COLOR = "#808080"
MISSING_COLOR = "#777777"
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


def _hex_to_rgb(color):
    color = color.lstrip("#")
    return tuple(int(color[i : i + 2], 16) for i in (0, 2, 4))


def _rgb_to_hex(rgb):
    return "#%02X%02X%02X" % tuple(max(0, min(255, round(c))) for c in rgb)


def _mix_hex(a, b, amount):
    ca = _hex_to_rgb(a)
    cb = _hex_to_rgb(b)
    return _rgb_to_hex(ca[i] * (1.0 - amount) + cb[i] * amount for i in range(3))


def _rng(seed):
    digest = hashlib.sha256(seed.encode("utf-8")).digest()
    return random.Random(digest)


def _doodle_bar_path(x, y, w, h, rng):
    """A wobbly rounded bar outline, like a marker doodle."""
    w = max(2.0, w)
    k = min(4.0, max(1.4, w * 0.2))
    j = min(1.05, max(0.3, h * 0.08))

    def jig(scale=1.0):
        return rng.uniform(-j, j) * scale

    top = y + 0.6
    bottom = y + h - 0.6
    x0 = x
    x1 = x + w
    mid_y = y + h * 0.5
    return (
        f"M{x0 + k:.2f} {top + jig():.2f} "
        f"C{x0 + w * 0.35:.2f} {top + jig():.2f} "
        f"{x0 + w * 0.65:.2f} {top + jig():.2f} "
        f"{x1 - k:.2f} {top + jig():.2f} "
        f"Q{x1 + jig(0.45):.2f} {y + h * 0.25:.2f} "
        f"{x1 + jig(0.4):.2f} {mid_y + jig(0.8):.2f} "
        f"Q{x1 + jig(0.45):.2f} {y + h * 0.75:.2f} "
        f"{x1 - k:.2f} {bottom + jig():.2f} "
        f"C{x0 + w * 0.65:.2f} {bottom + jig():.2f} "
        f"{x0 + w * 0.35:.2f} {bottom + jig():.2f} "
        f"{x0 + k:.2f} {bottom + jig():.2f} "
        f"Q{x0 + jig(0.45):.2f} {y + h * 0.75:.2f} "
        f"{x0 + jig(0.4):.2f} {mid_y + jig(0.8):.2f} "
        f"Q{x0 + jig(0.45):.2f} {y + h * 0.25:.2f} "
        f"{x0 + k:.2f} {top + jig():.2f} Z"
    )


def _doodle_scribble(x, y, w, h, color, rng):
    """Broken, wavy marker strokes inside a bar so it reads hand-coloured."""
    dark = _mix_hex(color, LOGO_BG, 0.5)
    light = _mix_hex(color, "#FFFFFF", 0.45)
    segments_dark = []
    segments_light = []
    end_x = x + w - 1.5
    for row, (frac, target) in enumerate(
        ((0.32, segments_dark), (0.68, segments_light))
    ):
        cursor = x + rng.uniform(1.0, 3.0)
        row_y = y + h * frac
        while cursor < end_x:
            length = rng.uniform(8.0, 24.0)
            seg_end = min(end_x, cursor + length)
            if seg_end - cursor < 1.5:
                break
            y_start = row_y + rng.uniform(-1.2, 1.2)
            y_end = row_y + rng.uniform(-1.2, 1.2)
            mid = (cursor + seg_end) / 2
            ctrl_y = row_y + rng.uniform(-1.7, 1.7)
            target.append(
                f"M{cursor:.2f} {y_start:.2f} Q{mid:.2f} {ctrl_y:.2f} {seg_end:.2f} {y_end:.2f}"
            )
            cursor = seg_end + rng.uniform(1.5, 4.5)
    out = []
    if segments_dark:
        out.append(
            f'<path d="{" ".join(segments_dark)}" fill="none" stroke="{dark}" '
            f'stroke-width="1" stroke-linecap="round" stroke-opacity="0.72"/>'
        )
    if segments_light:
        out.append(
            f'<path d="{" ".join(segments_light)}" fill="none" stroke="{light}" '
            f'stroke-width="0.9" stroke-linecap="round" stroke-opacity="0.5"/>'
        )
    return "".join(out)


def _doodle_legend_swatch(cx, cy, color, seed):
    rng = _rng(seed)
    x = cx - 5.0
    y = cy - 4.5
    fill = _doodle_bar_path(x, y, 10.0, 9.0, rng)
    outline = _doodle_bar_path(x - 0.35, y - 0.25, 10.7, 9.5, _rng(seed + ":outline"))
    outline_color = _mix_hex(color, LOGO_BG, 0.3)
    return (
        f'<path d="{fill}" fill="{color}" stroke="{outline_color}" stroke-width="0.8"/>'
        f'<path d="{outline}" fill="none" stroke="{_mix_hex(color, "#FFFFFF", 0.35)}" '
        f'stroke-width="0.9" stroke-linecap="round" stroke-opacity="0.85"/>'
    )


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
        f'<rect width="{width}" height="{height}" fill="{LOGO_BG}"/>'
        f'<rect x="0.5" y="0.5" width="{width - 1}" height="{height - 1}" '
        f'fill="none" stroke="{LOGO_BORDER}"/>'
    )
    parts.append(
        f'<text x="22" y="27" fill="{TEXT_COLOR}" font-family="{FONT}" font-size="15" '
        f'font-weight="600">{html.escape(title)}</text>'
    )
    parts.append(
        f'<text x="22" y="46" fill="{SUBTITLE_COLOR}" font-family="{FONT}" font-size="10.5">'
        f'{html.escape(subtitle)}</text>'
    )

    # Legend, on its own row under the subtitle so long titles never collide.
    lx = width - 26
    for app in reversed(apps):
        name = labels.get(app, app)
        text_w = max(60, int(len(name) * 6.4))
        lx -= text_w
        color = APP_COLORS.get(app, "#999999")
        parts.append(_doodle_legend_swatch(lx - 12, 65, color, f"legend:{app}"))
        parts.append(
            f'<text x="{lx}" y="69" fill="{LEGEND_COLOR}" font-family="{FONT}" font-size="11">'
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
            f'<text x="22" y="{y + 15}" fill="{LABEL_COLOR}" font-family="{FONT}" font-size="12.5">'
            f'{html.escape(label)}</text>'
        )
        if y > header_h:
            parts.append(
                f'<line x1="22" y1="{y - 12}" x2="{width - 22}" y2="{y - 12}" '
                f'stroke="{GRID_COLOR}" stroke-width="1"/>'
            )
        parts.append(
            f'<line x1="{baseline_x}" y1="{y - 2}" x2="{baseline_x}" '
            f'y2="{y + len(apps) * (bar_h + bar_gap) + 2}" stroke="{BASELINE_COLOR}" stroke-width="1"/>'
        )
        for i, app in enumerate(apps):
            value = values.get(app)
            by = y + i * (bar_h + bar_gap)
            color = APP_COLORS.get(app, "#999999")
            if value is None:
                parts.append(
                    f'<text x="{left + 6}" y="{by + bar_h - 1}" fill="{MISSING_COLOR}" '
                    f'font-family="{FONT}" font-size="10">n/a</text>'
                )
                continue
            length = bar_length(value, minimum)
            if length > 0:
                seed = f"bar:{key}:{app}"
                shape = _doodle_bar_path(left, by, length, bar_h, _rng(seed))
                outline = _doodle_bar_path(
                    left - 0.7,
                    by - 0.55,
                    length + 1.4,
                    bar_h + 0.9,
                    _rng(seed + ":outline"),
                )
                parts.append(
                    f'<path d="{shape}" fill="{color}" stroke="{_mix_hex(color, LOGO_BG, 0.35)}" '
                    f'stroke-width="0.9"/>'
                )
                parts.append(_doodle_scribble(left, by, length, bar_h, color, _rng(seed + ":scribble")))
                parts.append(
                    f'<path d="{outline}" fill="none" stroke="{_mix_hex(color, "#0A0A0A", 0.25)}" '
                    f'stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"/>'
                )
                sketch = _doodle_bar_path(
                    left + 0.5,
                    by + 0.7,
                    max(1.0, length - 1.0),
                    max(4.0, bar_h - 1.4),
                    _rng(seed + ":sketch"),
                )
                parts.append(
                    f'<path d="{sketch}" fill="none" '
                    f'stroke="{_mix_hex(color, "#FFFFFF", 0.32)}" stroke-width="0.8" '
                    f'stroke-linecap="round" stroke-linejoin="round" stroke-opacity="0.72"/>'
                )
            value_text = fmt_value(value, kind)
            tx = left + length + (6 if length > 0 else 4)
            parts.append(
                f'<text x="{tx:.2f}" y="{by + bar_h - 1}" fill="{VALUE_COLOR}" '
                f'font-family="{FONT}" font-size="10.5">{html.escape(value_text)}</text>'
            )
        y += row_h

    parts.append(
        f'<text x="22" y="{height - 16}" fill="{FOOTER_COLOR}" font-family="{FONT}" font-size="10">'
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
