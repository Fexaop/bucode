#!/usr/bin/env python3
"""Merge the 4-way benchmark TSVs into one medians file for graph.py."""

import csv
import os

from graph import read_tsv

PREFIX = os.path.join(os.path.dirname(os.path.abspath(__file__)), "results", "2026-12-27-4way")
medians = dict(read_tsv(f"{PREFIX}.tsv"))

for suffix, key, scenario, source in (
    ("typing-plain", "type_plain_ms", None, "median_ms"),
    ("typing-rust", "type_rust_ms", None, "median_ms"),
    ("typing-rust-large", "type_large_ms", None, "median_ms"),
    ("scroll", "scroll_ms", None, "median_ms"),
    ("openfile", "open_ready_s", "rust-5m", "ready_s"),
    ("openfile", "open_peak_mib", "rust-5m", "peak_rss_mib"),
):
    for (app, metric), value in read_tsv(f"{PREFIX}-{suffix}.tsv", scenario=scenario).items():
        if metric == source:
            medians[(app, key)] = value

with open(f"{PREFIX}-footprint.tsv", encoding="utf-8") as handle:
    for row in csv.DictReader(handle, delimiter="\t"):
        medians[(row["app"], "install_mib")] = float(row["install_mib"])

with open(f"{PREFIX}-summary.tsv", "w", encoding="utf-8") as handle:
    handle.write("# medians\n")
    for (app, metric), value in medians.items():
        handle.write(f"{app}\t{metric}\t{value}\n")
