#!/usr/bin/env bash
# Generates the clips replayed by tools/dvrip-sim. Needs a full system ffmpeg.
set -euo pipefail
cd "$(dirname "$0")/.."; mkdir -p samples
gen() { # size seconds codec-args output
  ffmpeg -v error -y -f lavfi -i "testsrc2=size=$1:rate=15:duration=10,noise=alls=8:allf=t" \
    -pix_fmt yuv420p "${@:3}" "samples/$2"
}
x265='aud=1:keyint=30:bframes=0:repeat-headers=1:log-level=error'
gen 2880x1616 main.h265 -c:v libx265 -preset fast -b:v 4M -x265-params "$x265" -f hevc
gen 800x448 sub.h265 -c:v libx265 -preset fast -b:v 400k -x265-params "$x265" -f hevc
gen 800x448 sub.h264 -c:v libx264 -preset fast -b:v 600k -bf 0 -g 30 -x264-params aud=1 -f h264
gen 800x448 sub.mjpeg -c:v mjpeg -q:v 6 -f mjpeg
