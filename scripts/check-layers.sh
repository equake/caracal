#!/usr/bin/env bash
# The pieces can only be changed for others while they do not know each other. See
# docs/architecture.md.
set -euo pipefail
cd "$(dirname "$0")/.."

failed=0
# Fails if a crate needs, directly or not, any of the packages that match.
without() {
    local crate="$1" pattern="$2" found
    found="$(cargo tree --locked -p "$crate" -e normal --prefix none --target all |
        awk '{ print $1 }' | sort -u | grep -Ex "$pattern" || true)"
    if [ -n "$found" ]; then
        echo "$crate must not need:" $found >&2
        failed=1
    fi
}

drawing='slint.*|i-slint.*|winit|wgpu'
ffmpeg='ffmpeg.*|nvr-media'
protocols='nvr-(dvrip|dahua|rtsp|onvif|meari|xmcloud|ibcloud|dhcloud|driver-.*|drivers)'

without nvr-device "$drawing|$ffmpeg|nvr-(dvrip|dahua|rtsp|onvif|meari|xmcloud|ibcloud|dhcloud|drivers?.*|core|playback|ui)"
without nvr-drivers "$drawing|$ffmpeg|nvr-(core|playback|ui)"
for crate in nvr-dvrip nvr-dahua nvr-rtsp nvr-onvif nvr-meari nvr-xmcloud nvr-ibcloud nvr-dhcloud; do
    without $crate "$drawing|$ffmpeg|nvr-(device|core|playback|ui)"
done
without nvr-core "$drawing|$ffmpeg|$protocols"
without nvr-playback "$drawing|$protocols"
without nvr-media "slint.*|i-slint.*|winit|$protocols"
without nvr-ui "$protocols"
exit $failed
