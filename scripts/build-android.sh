#!/usr/bin/env bash
# Builds a debug-signed APK without Gradle.
# build-android.sh aarch64|x86_64   ->   target/caracal-<arch>.apk
#
# Needs ANDROID_HOME (platform, build-tools, NDK r30+: the prebuilt Skia uses its libc++) and JAVA_HOME (JDK 17+);
# defaults to copies under .deps/android.
set -euo pipefail
cd "$(dirname "$0")/.."
arch="$1"
case "$arch" in aarch64) abi=arm64-v8a ;; x86_64) abi=x86_64 ;; *) echo "unknown arch $arch" >&2; exit 1 ;; esac
export ANDROID_HOME="${ANDROID_HOME:-$PWD/.deps/android/sdk}"
export JAVA_HOME="${JAVA_HOME:-$PWD/.deps/android/jdk/usr/lib/jvm/java-21-openjdk-amd64}"
export PATH="$JAVA_HOME/bin:$PATH"
newest() { printf '%s\n' "$@" | sort -V | tail -1; }
export ANDROID_NDK_HOME="${ANDROID_NDK_HOME:-$(newest "$ANDROID_HOME"/ndk/*)}"
export ANDROID_NDK="$ANDROID_NDK_HOME"
tools="$(newest "$ANDROID_HOME"/build-tools/*)"
platform="$(newest "$ANDROID_HOME"/platforms/*)/android.jar"

[ -d ".deps/ffmpeg-android-$arch/lib" ] || scripts/build-ffmpeg.sh android "$arch"

target="$arch-linux-android"
llvm=$(echo "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*)
env_target=${target//-/_}
export FFMPEG_DIR="$PWD/.deps/ffmpeg-android-$arch"
export "CC_$env_target=$llvm/bin/${target}26-clang" "CXX_$env_target=$llvm/bin/${target}26-clang++"
export "AR_$env_target=$llvm/bin/llvm-ar"
# Fail here, not on the device, if a symbol is missing.
export "CARGO_TARGET_${env_target^^}_LINKER=$llvm/bin/${target}26-clang"
export "CARGO_TARGET_${env_target^^}_RUSTFLAGS=-Clink-arg=-Wl,-z,defs"
export "BINDGEN_EXTRA_CLANG_ARGS_$env_target=--target=${target}26 --sysroot=$llvm/sysroot"
export CARGO_NDK_SYSROOT_PATH="$llvm/sysroot"
cargo build --release --target "$target" -p caracal-android

out="target/apk-$arch"
rm -rf "$out"
mkdir -p "$out/lib/$abi" "$out/assets"
python3 scripts/licences.py caracal-android "$target" "$out/assets/LICENCES.txt"
cp "target/$target/release/libcaracal.so" "$out/lib/$abi/"
"$tools/aapt2" compile --dir apps/android/res -o "$out/res.zip"
"$tools/aapt2" link "$out/res.zip" -A "$out/assets" -o "$out/base.apk" -I "$platform" --manifest apps/android/AndroidManifest.xml
# Native libraries stay uncompressed and page aligned: Android maps them directly.
(cd "$out" && zip -q -0 base.apk "lib/$abi/libcaracal.so")
"$tools/zipalign" -P 16 -f 4 "$out/base.apk" "$out/aligned.apk"
key=.deps/android/debug.keystore
[ -f "$key" ] || keytool -genkeypair -keystore "$key" -storepass android -keypass android \
  -alias debug -keyalg RSA -validity 10000 -dname CN=debug
"$tools/apksigner" sign --ks "$key" --ks-pass pass:android --out "target/caracal-$arch.apk" "$out/aligned.apk"
ls -l "target/caracal-$arch.apk"
