#!/usr/bin/env bash
# Opens the release build against the fake recorder and checks that it really shows
# video: frames are only decoded once the window has a working GPU context.
set -euo pipefail
cd "$(dirname "$0")/.."
log=$(mktemp)
clip=crates/media/tests/data/red.h265
target/release/nvr-dvrip-sim "$clip" "$clip" 4 10 &
sim=$!
trap 'kill $sim ${app:-} 2>/dev/null || true' EXIT
sleep 2
kill -0 $sim 2>/dev/null || { echo "the fake recorder did not start" >&2; exit 1; }
# CI machines may have no GPU.
export SLINT_WGPU_CPU=1
CARACAL_HOST=127.0.0.1 RUST_LOG=info target/release/caracal 1 >"$log" 2>&1 &
app=$!
for _ in $(seq 60); do
  sleep 1
  # Three small pictures and the enlarged one, each past 30 frames.
  if grep -qE 'decoded: (h265/[cg]pu ([3-9][0-9]|[0-9]{3,})(, )?){4}$' "$log"; then
    grep 'decoded:' "$log" | tail -1
    exit 0
  fi
  kill -0 $app 2>/dev/null || break
done
echo "no video; log:" >&2
tail -60 "$log" >&2
exit 1
