#!/usr/bin/env bash
# Measures CPU and memory of the desktop app against the fake recorder.
# bench.sh <sub clip> [channel to enlarge]     (run make-samples.sh first)
set -euo pipefail
cd "$(dirname "$0")/.."
log=$(mktemp)
target/release/nvr-dvrip-sim samples/main.h265 "$1" 9 15 >/dev/null & sim=$!
trap 'kill $sim ${app:-} 2>/dev/null || true; rm -f "$log"' EXIT
sleep 0.5
kill -0 $sim
CARACAL_HOST=127.0.0.1 RUST_LOG=nvr_ui=info target/release/caracal ${2:-} 2>"$log" & app=$!
sleep 10
ticks() { awk '{print $14+$15}' /proc/$app/stat; }
a=$(ticks); sleep 15; b=$(ticks)
awk -v t=$((b - a)) -v hz="$(getconf CLK_TCK)" 'BEGIN{printf "cpu %.1f%% of a core, ", t/15/hz*100}'
awk '/^Rss|^Pss:/{printf "%s %.0f MB, ", $1, $2/1024} END{print ""}' /proc/$app/smaps_rollup
tail -1 "$log"
