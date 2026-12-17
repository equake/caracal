#!/usr/bin/env bash
# Builds the trimmed, LGPL-only, static FFmpeg that crates/media links against.
# Result: .deps/ffmpeg, or .deps/ffmpeg-android-<arch> for Android.
#
# build-ffmpeg.sh                          for this machine
#                                          (Windows: from an MSYS2 shell that has the
#                                          MSVC tools, nasm, make and diffutils)
# build-ffmpeg.sh android aarch64|x86_64   needs ANDROID_NDK_HOME
set -euo pipefail

VERSION=9.1
SHA256=1a4d394ae63d190a526cd052eb4415c156b5c5e2df37efab41a7de0b8fde2433
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TARGET="${1:-$(uname -s)}"
PREFIX="$ROOT/.deps/ffmpeg"
SRC="$ROOT/.deps/ffmpeg-src"
# Optional local sysroot with -dev packages, for machines without root access.
SYSROOT="$ROOT/.deps/sysroot/usr"

mkdir -p "$SRC"
if [ ! -x "$SRC/ffmpeg-$VERSION/configure" ]; then
  curl -fL "https://ffmpeg.org/releases/ffmpeg-$VERSION.tar.xz" -o "$SRC/ffmpeg.tar.xz"
  if command -v sha256sum >/dev/null; then sha=(sha256sum); else sha=(shasum -a 256); fi
  echo "$SHA256  $SRC/ffmpeg.tar.xz" | "${sha[@]}" -c -
  tar -C "$SRC" -xf "$SRC/ffmpeg.tar.xz"
fi

hw=()
cflags=""
decoders=h264,hevc,mjpeg,pcm_alaw,pcm_mulaw,aac
case "$TARGET" in
  android)
    arch="$2"
    PREFIX="$ROOT/.deps/ffmpeg-android-$arch"
    bin=$(echo "$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*/bin)
    decoders+=,h264_mediacodec,hevc_mediacodec
    hw=(--enable-jni --enable-mediacodec --enable-cross-compile --target-os=android
      --arch="$arch" --cc="$bin/$arch-linux-android26-clang" --cxx="$bin/$arch-linux-android26-clang++"
      --ar="$bin/llvm-ar" --nm="$bin/llvm-nm" --ranlib="$bin/llvm-ranlib" --strip="$bin/llvm-strip")
    if [ "$arch" = x86_64 ]; then
      export PATH="$SYSROOT/bin:$PATH" # nasm
    fi ;;
  Linux)
    hw=(--enable-vaapi --enable-libdrm --enable-hwaccel=h264_vaapi,hevc_vaapi,mjpeg_vaapi)
    if [ -d "$SYSROOT/include" ]; then
      export PATH="$SYSROOT/bin:$PATH"
      cflags="-I$SYSROOT/include -I$SYSROOT/include/libdrm"
      export PKG_CONFIG_PATH="$SYSROOT/lib/x86_64-linux-gnu/pkgconfig"
      export PKG_CONFIG_SYSROOT_DIR="$ROOT/.deps/sysroot"
    fi ;;
  Darwin)
    hw=(--enable-videotoolbox --enable-hwaccel=h264_videotoolbox,hevc_videotoolbox) ;;
  MINGW*|MSYS*)
    # MSYS2 has an unrelated link.exe, so the MSVC tools must come first.
    PATH="$(dirname "$(command -v cl.exe)"):$PATH"
    hw=(--toolchain=msvc --arch=x86_64 --target-os=win64
      --enable-d3d11va --enable-hwaccel=h264_d3d11va2,hevc_d3d11va2) ;;
esac

# One build directory per target, so that switching does not mix objects.
BUILD="$SRC/build-$(basename "$PREFIX")"
mkdir -p "$BUILD"
cd "$BUILD"
"$SRC/ffmpeg-$VERSION/configure" --prefix="$PREFIX" \
  --disable-everything --disable-autodetect --disable-programs --disable-doc \
  --disable-network --disable-avdevice --disable-avfilter --disable-swscale \
  --disable-shared --enable-static --enable-pic --enable-small \
  --enable-decoder="$decoders" \
  --enable-parser=h264,hevc,mjpeg,aac \
  --enable-bsf=h264_mp4toannexb,hevc_mp4toannexb,extract_extradata \
  --enable-muxer=mp4 --enable-protocol=file \
  ${cflags:+--extra-cflags="$cflags"} "${hw[@]}"
make -j"$(getconf _NPROCESSORS_ONLN)"
make install

case "$TARGET" in
  MINGW*|MSYS*) # The names the MSVC linker looks for.
    for lib in "$PREFIX"/lib/lib*.a; do
      name="$(basename "$lib" .a)"
      cp "$lib" "$PREFIX/lib/${name#lib}.lib"
    done ;;
esac
