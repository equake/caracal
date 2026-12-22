# Development guide

This guide covers building, packaging, testing, simulators and debugging. For
using the app, see the [user guide](user-guide.md). For workspace architecture
and agent instructions, see [AGENTS.md](../AGENTS.md).

## Desktop build

Needs Rust 1.95+, `nasm`, `clang`/`libclang`, `pkg-config` and, on Linux,
`libva-dev`, `libdrm-dev` and `libasound2-dev`.

```sh
scripts/build-ffmpeg.sh      # once: trimmed, static, LGPL-only FFmpeg
cargo build --release
target/release/caracal
```

On Windows use the MSVC toolchain, and run `build-ffmpeg.sh` from an MSYS2
shell that inherits the Visual Studio environment; `.github/workflows/ci.yml`
shows how.

## Android build

Needs the Android SDK (platform 36, build-tools, **NDK r30 or newer**), JDK 17+
and `rustup target add aarch64-linux-android`. No Gradle.

```sh
export ANDROID_HOME=... JAVA_HOME=...
scripts/build-android.sh aarch64     # or x86_64 for the emulator
adb install -r target/caracal-aarch64.apk
```

On Linux, run the emulator on an Intel or software GPU: with NVIDIA, text is
drawn with missing pieces.

## Packaging and releases

`scripts/package.sh` packs `target/release/caracal` for the system it runs on:
`.deb` and `.tar.gz`, `.dmg`, or a Windows installer (with Inno Setup).

CI packs and opens the app from the package. On pull requests it does this only
for Linux. For the three systems, start the workflow by hand (Actions > CI > Run
workflow). Pushing a tag such as `v0.2.0`, equal to the version in `Cargo.toml`,
also leaves the packages in a draft release.

The `.deb` needs Ubuntu 24.04 or Debian 13. The `.dmg` needs an Apple silicon Mac
with macOS 12.

Packages are not signed with trusted developer certificates yet; the macOS
package uses an ad-hoc signature and is not notarized. As a result, macOS blocks
the first start (System Settings > Privacy & Security > Open Anyway) and Windows
may warn.

## Tests and checks

```sh
scripts/check.sh             # what CI checks, tests included
scripts/check-layers.sh      # only that the crates do not know what they should not
cargo test -p nvr-secrets -- --ignored  # writes a test entry to your real vault
scripts/make-samples.sh      # needs a system ffmpeg with x264 and x265
cargo build --release --workspace
scripts/smoke.sh                       # opens the app and expects video
scripts/bench.sh samples/sub.h265      # 9 cameras
scripts/bench.sh samples/sub.h265 1    # 9 cameras plus one main stream
```

`scripts/check.sh` runs formatting, Clippy with warnings denied, workspace tests,
the release build, the limits between crates and checks for mobile Rust targets.
For Android it uses the NDK of `ANDROID_HOME`, or of `.deps/android/sdk`.

## Simulators and sample media

Like the XMEye simulator, the Dahua simulator requires real Annex-B main and sub
clips (`<main clip> <sub clip> [channels] [fps]`, or `--main-clip`/`--sub-clip`
and `--channels`/`--fps`). `scripts/make-samples.sh` generates `samples/` (the
tiny files in `crates/media/tests/data/` also work).

To try the Dahua/Intelbras ecosystem without hardware:

```sh
cargo run -p nvr-dahua-sim -- samples/main.h265 samples/sub.h265 9 15 --profile nvr --http 8080 --rtsp 8554 --rpc2 5000
cargo run -p nvr-dahua-sim -- samples/main.h265 samples/sub.h265 1 15 --profile modern --http 8081 --rtsp 8555 --rpc2 5001
cargo run -p nvr-dahua-sim -- samples/sub.h264 samples/sub.h264 2 15 --profile legacy --http 8082 --rtsp 8556 --rpc2 5002
cargo run -p nvr-dahua-sim -- samples/sub.h265 samples/sub.h265 9 15 --profile rpc2 --rtsp 8557 --rpc2 5003
cargo run -p nvr-dahua-sim -- samples/main.h265 samples/sub.h265 9 15 --profile recordings --http 8080 --rtsp 8554 --rpc2 5000
```

The `recordings` profile adds finite VOD, `mediaFileFind` pagination, NTP/ABAC
timestamps and recording types. `--playback-realtime` delivers VOD at the
original rate and `--playback-no-clock` omits absolute timing to test honest
`Unsupported` handling.

The default command without flags uses `channels=9`, `fps=15` and the
9-channel `nvr` profile (Cam 1 to Cam 9). Use `--channels N` to change how many
channels it exposes, and `--offline 8,9` to make specific 1-based channels
answer RTSP 404.

By default it binds and advertises `127.0.0.1`, so it appears only once in the
app's search on the same computer. For other devices on the LAN, use
`--bind-ip 0.0.0.0 --advertise-ip <this computer's LAN IP>`. The default
simulator user is `admin` and password is `secret`. Audio is a per-channel
G.711 tone (PCMA/PCMU) at 8 kHz.

Point the app at `127.0.0.1` with the HTTP port, or for the RPC2 profile at the
RPC2 port (the driver probes HTTP first and then falls back).

To try a Yoosee/Gwell camera without hardware:

```sh
cargo run -p nvr-yoosee-sim -- crates/media/tests/data/red.h264 --rtsp 8554 --onvif 5001
cargo run -p nvr-yoosee-sim -- crates/media/tests/data/red.h264 --udp-only --rtsp 8555 --onvif 5002
cargo run -p nvr-yoosee-sim -- crates/media/tests/data/red.h264 --odd-transport --locked --rtsp 8556 --onvif 5003
```

The simulator serves RTSP on port 554 and ONVIF on 5000 by default, which needs
privilege on Linux; the examples above use higher ports. It uses user `admin` and
password `secret`, and answers with the realm `HIipCamera`. `--udp-only`
refuses interleaved TCP media (RTP goes over UDP), `--odd-transport` replies with a
`Transport` header without `/TCP`, `--locked` answers 405 to every RTSP request (as
firmware does before its cloud handshake), and `--no-audio` leaves audio out of the
SDP. Use `--user`, `--password`, `--model` and `--firmware` to change what it tells.
Set `CARACAL_DRIVER=yoosee` and point the app at `127.0.0.1` with the RTSP port; the
driver reads ONVIF on port 5000 only, so a simulator on another ONVIF port still
streams video and shows the default model name.

## Debugging

Useful commands for inspecting device behavior:

```sh
# Show what a device says about itself when it is not recognized.
cargo run -p nvr-dvrip --example ask

# Print the device details for a camera.
cargo run -p nvr-driver-xmeye --example details [camera]

# Print events using the names the firmware gives them.
cargo run -p nvr-dvrip --example events

# Show raw LAN discovery results.
cargo run -p nvr-dvrip --example search
```

`RUST_LOG=nvr_ui=info` prints decoding statistics.

To open a device without saving it, set `CARACAL_HOST` and, where needed,
`CARACAL_PORT`, `CARACAL_USER`, `CARACAL_PASSWORD` and `CARACAL_DRIVER`
(`xmeye`, the default, `dahua` or `yoosee`). The same ones serve to pass a camera on to
any number of viewers, without the interface:

```sh
cargo run -p nvr-drivers --example relay -- 1 127.0.0.1:9000
ffplay tcp://127.0.0.1:9000
```

To try the cloud from the command line, set `CARACAL_SERIAL` (with or without
`CARACAL_HOST`). From the local network, `CARACAL_CLOUD_OUTSIDE=1` skips the
local addresses, as from elsewhere: on most routers that ends at the relay.

The Intelbras Cloud and Easy4IP tunnels are tested with a cloud on the same
machine (`crates/ibcloud/src/fake.rs`, `crates/dhcloud/src/fake.rs`) and the
Dahua simulator behind it, with lost datagrams in the Easy4IP case.

## Adding a language

The interface is in English and Portuguese. To add a language:

1. Copy `crates/ui/lang/pt/LC_MESSAGES/nvr-ui.po`.
2. Translate it.
3. Add the language name to `crates/ui/ui/settings.slint` and
   `crates/ui/src/language.rs`.

A test finds missing texts.
