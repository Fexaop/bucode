#!/usr/bin/env python3
"""Render the compact README chart from the summary TSV (run summary.py first)."""

import math
import os
import sys

# bench/typing.py would shadow the standard library, so search this folder last.
sys.path.append(sys.path.pop(0))
import urllib.request

from fontTools.pens.svgPathPen import SVGPathPen
from fontTools.ttLib import TTFont

from graph import read_tsv

RESULTS = os.path.join(os.path.dirname(os.path.abspath(__file__)), "results")
medians = read_tsv(os.path.join(RESULTS, "2026-12-27-4way-summary.tsv"))
APPS = (("bucode", "bucode", "url(#brand)"), ("rscode", "rscode", "#8c8c8c"),
        ("vscode", "VS Code", "#5c5c5c"), ("zed", "Zed", "#424242"))
PANELS = (
    ("ready_s", "Time to ready", "s", 2),
    ("peak_rss_mib", "Peak memory", "MiB", 0),
    ("pss_mib", "Idle memory", "MiB", 0),
    ("type_plain_ms", "Typing latency*", "ms", 2),
    ("open_ready_s", "Open a 5 MiB file", "s", 2),
    ("install_mib", "Install size", "MiB", 0),
)


def text(x, y, value, size=12, fill="#A3A3A3", weight=400, anchor="start"):
    return (f'<text x="{x}" y="{y}" fill="{fill}" font-size="{size}" '
            f'font-weight="{weight}" text-anchor="{anchor}">{value}</text>')


BASE = "https://raw.githubusercontent.com/google/fonts/main/ofl/"
CACHE = "/tmp/f"
os.makedirs(CACHE, exist_ok=True)
FONTS, GLYPHS = {}, {}
for tag, name, url in (("s", "pixel.ttf", "pressstart2p/PressStart2P-Regular.ttf"),
                       ("m", "plex.ttf", "ibmplexmono/IBMPlexMono-Regular.ttf")):
    path = os.path.join(CACHE, name)
    if not os.path.exists(path):
        urllib.request.urlretrieve(BASE + url, path)
    FONTS[tag] = TTFont(path)


def type_(x, y, value, size, fill, font="m", track=0, anchor="start"):
    """Text as outlines, so it looks the same on every machine."""
    face = FONTS[font]
    cmap, glyphs = face.getBestCmap(), face.getGlyphSet()
    scale = size / face["head"].unitsPerEm
    uses, cursor = [], 0.0
    for char in value:
        name = cmap.get(ord(char), ".notdef")
        key = f"{font}{ord(char)}"
        if key not in GLYPHS:
            pen = SVGPathPen(glyphs)
            glyphs[name].draw(pen)
            GLYPHS[key] = pen.getCommands()
        uses.append(f'<use href="#{key}" x="{cursor:.0f}"/>')
        cursor += glyphs[name].width + track / scale
    if anchor == "end":
        x -= cursor * scale
    return (f'<g fill="{fill}" transform="translate({x:.1f} {y}) scale({scale:.5f} {-scale:.5f})">'
            + "".join(uses) + "</g>")


SHADES = {"bucode": "#BC13FE", "rscode": "#8F8A94", "vscode": "#6B6670", "zed": "#55515A"}
W, X0, K, TOP, GROUP = 900, 372, 0.74, 150, 108
H = TOP + GROUP * len(PANELS) + 48
out = [type_(36, 86, "Barely there.", 40, "#F4F0F6", "s"),
       type_(W - 36, 66, "BUCODE 0.2.0", 11, "#BC13FE", track=2, anchor="end"),
       type_(W - 36, 86, "LOG SCALE / LOWER IS BETTER", 10, "#8F8A94", track=1.5, anchor="end")]
for index, (key, title, unit, places) in enumerate(PANELS):
    y = TOP + index * GROUP
    values = {app: medians[(app, key)] for app, _n, _c in APPS}
    low = values["bucode"]
    lead = min(v for a, v in values.items() if a != "bucode") / low
    ratio = f"{lead:.0f}" if lead >= 10 else f"{lead:.1f}"
    out.append(f'<path d="M36 {y - 8}H{W - 36}" stroke="#242126"/>')
    out.append(type_(36, y + 52, f"{ratio}\u00d7", 32, "#F4F0F6", "s"))
    out.append(type_(38, y + 78, title.upper(), 10, "#8F8A94", track=1.5))
    for row, (app, name, _c) in enumerate(APPS):
        cy = y + 10 + row * 22
        length = max(16, K * 12 * (1 + math.log(values[app] / low) / math.log(1.1)))
        end, color = X0 + length, SHADES[app]
        ink = "#F4F0F6" if app == "bucode" else "#8F8A94"
        delay = f"style=\"animation-delay:{index * .09 + row * .05:.2f}s\""
        out.append(type_(X0 - 14, cy + 4, name, 11, ink, anchor="end"))
        out.append(f'<path class="t" {delay} d="M{X0} {cy}L{end - 5:.1f} {cy - 4.5}V{cy + 4.5}Z" fill="url(#{app})"/>')
        out.append(f'<g class="h" {delay.replace(chr(34) + "animation", chr(34) + f"--d:{-length:.0f}px;animation")}>'
                   f'<circle cx="{end - 5:.1f}" cy="{cy}" r="5" fill="{color}"/>'
                   f'<circle cx="{end - 5:.1f}" cy="{cy}" r="1.8" fill="#fff"/></g>')
        out.append(type_(end + 10, cy + 4, f"{values[app]:,.{places}f} {unit}", 11, ink))
out.append(type_(36, H - 18, "Big figures: lead over next best. Medians, Linux/X11, Ryzen 7 5800HS. *Typing: software rendering.",
                 10, "#6B6670"))

defs = "".join(f'<linearGradient id="{a}"><stop stop-color="{c}" stop-opacity="0"/>'
               f'<stop offset="1" stop-color="{c}"/></linearGradient>' for a, c in SHADES.items())
defs += "".join(f'<path id="{k}" d="{d}"/>' for k, d in GLYPHS.items())
style = ("<style>.t{transform-box:fill-box;transform-origin:left;animation:t 1s cubic-bezier(.16,1,.3,1) backwards}"
         ".h{animation:h 1s cubic-bezier(.16,1,.3,1) backwards}"
         "@keyframes t{from{transform:scaleX(0)}}@keyframes h{from{transform:translateX(var(--d))}}"
         "@media (prefers-reduced-motion:reduce){.t,.h{animation:none}}</style>")
svg = (f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" role="img" '
       'aria-label="bucode benchmarks against rscode, VS Code and Zed, log scale">'
       f'{style}<defs>{defs}</defs><rect width="{W}" height="{H}" rx="18" fill="#0A090B"/>' + "".join(out) + "</svg>")
with open(os.path.join(RESULTS, "2026-12-27-4way-readme.svg"), "w", encoding="utf-8") as handle:
    handle.write(svg + "\n")
