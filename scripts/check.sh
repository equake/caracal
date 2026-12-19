#!/usr/bin/env bash
# What CI checks, as far as it can be done on one computer without opening windows.
set -euo pipefail
cd "$(dirname "$0")/.."

cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --workspace --locked
for target in aarch64-linux-android aarch64-apple-ios; do
    cargo check --locked --target $target -p nvr-device -p nvr-dvrip -p nvr-xmcloud -p nvr-dahua -p nvr-driver-xmeye -p nvr-driver-dahua -p nvr-scan
done
echo "All good."
