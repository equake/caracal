#!/usr/bin/env bash
# What CI checks, as far as it can be done on one computer without opening windows.
set -euo pipefail
cd "$(dirname "$0")/.."

# Building for Android takes the C compiler of its NDK, for the cryptography.
if [ -z "${CC_aarch64_linux_android:-}" ]; then
    sdk="${ANDROID_HOME:-.deps/android/sdk}"
    for bin in "$sdk"/ndk/*/toolchains/llvm/prebuilt/*/bin; do
        if [ -x "$bin/aarch64-linux-android26-clang" ]; then
            bin="$(cd "$bin" && pwd)"
            export CC_aarch64_linux_android="$bin/aarch64-linux-android26-clang"
            export AR_aarch64_linux_android="$bin/llvm-ar"
        fi
    done
fi

scripts/check-layers.sh
cargo fmt --all --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo build --release --workspace --locked
for target in aarch64-linux-android aarch64-apple-ios; do
    cargo check --locked --target $target -p nvr-core -p nvr-drivers -p nvr-scan
done
echo "All good."
