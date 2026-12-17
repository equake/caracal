# Caracal

Light client for DVRs and NVRs, starting with XMEye/Sofia (Xiongmai,
DVRIP protocol). **Status: phase 0, a technical prototype.** It only shows live
video; administration, playback and cloud access are not implemented.

## Layout

| Crate | Role |
|---|---|
| `crates/device` | Vendor-neutral contract every driver implements |
| `crates/dvrip` | Xiongmai protocol |
| `crates/driver-xmeye` | `device` on top of `dvrip` |
| `crates/media` | FFmpeg decoding, GPU with software fallback |
| `crates/core` | Sessions and reconnection, shared by every front end |
| `crates/ui` | Slint interface |
| `apps/desktop` | Linux, macOS and Windows executable |
| `apps/android` | Android app |
| `tools/dvrip-sim` | Fake recorder for tests and benchmarks |

`core`, `media` and `ui` must not know any vendor protocol. Only `ui` and `apps`
may depend on Slint.

## Build

Needs Rust 1.95+, `nasm`, `clang`/`libclang`, `pkg-config` and, on Linux,
`libva-dev` and `libdrm-dev`.

```sh
scripts/build-ffmpeg.sh      # once: trimmed, static, LGPL-only FFmpeg
cargo build --release
target/release/caracal
```

To skip the connection screen, set `CARACAL_HOST`, `CARACAL_USER` and `CARACAL_PASSWORD`; an
argument (`caracal 1`) then starts with that channel enlarged. Click a camera to
enlarge it. `RUST_LOG=nvr_ui=info` prints decoding statistics.

On Windows use the MSVC toolchain, and run `build-ffmpeg.sh` from an MSYS2 shell that
inherits the Visual Studio environment; `.github/workflows/ci.yml` shows how.

### Android

Needs the Android SDK (platform 36, build-tools, **NDK r30 or newer**), JDK 17+ and
`rustup target add aarch64-linux-android`. No Gradle.

```sh
export ANDROID_HOME=... JAVA_HOME=...
scripts/build-android.sh aarch64     # or x86_64 for the emulator
adb install -r target/caracal-aarch64.apk
```

Up to the number of hardware decoders the phone offers, streams use MediaCodec; the
rest are decoded in software. On Linux, run the emulator on an Intel or software
GPU: with NVIDIA, text is drawn with missing pieces.

DVRIP is not encrypted. Use it on a trusted network or a VPN, and never expose
port 34567 to the internet.

## Test and measure

```sh
cargo test --workspace
scripts/make-samples.sh      # needs a system ffmpeg with x264 and x265
cargo build --release --workspace
scripts/smoke.sh                       # opens the app and expects video
scripts/bench.sh samples/sub.h265      # 9 cameras
scripts/bench.sh samples/sub.h265 1    # 9 cameras plus one main stream
```

## Licence

MIT. Binaries include FFmpeg (LGPL 2.1 or later) and Slint (royalty-free licence,
which requires attribution). Both need to be credited in the app before release.
