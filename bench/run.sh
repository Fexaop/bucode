#!/usr/bin/env bash
# Runs the four-way whole-app startup benchmark from bench/RESULTS_4WAY.md.
#
# Expects:
#   target/release/bucode                 cargo build --release (run below)
#   $RSCODE  rscode Linux release binary  default: /tmp/rscode-release/RSCode-linux-x64/rscode
#   $VSCODE  VS Code Electron binary      default: /usr/share/code/code
#   $ZED     Zed editor binary            default: /usr/lib/zed/zed-editor
#   $FOLDER  workspace opened by all      default: /tmp/rscode-probe
# Overrides: RUNS, LONG_RUNS, IDLE_FROM, IDLE_SECONDS, OUT.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --locked --release
python3 bench/bench.py \
  --folder "${FOLDER:-/tmp/rscode-probe}" \
  --runs "${RUNS:-6}" \
  --long-runs "${LONG_RUNS:-3}" \
  --idle-from "${IDLE_FROM:-60}" \
  --idle-seconds "${IDLE_SECONDS:-30}" \
  --out "${OUT:-bench/results/$(date +%F).tsv}" \
  "$@"
