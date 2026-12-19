# Caracal

Light client for DVRs and NVRs, with XMEye/Sofia (Xiongmai, DVRIP protocol) and
Dahua/Intelbras (HTTP CGI + RTSP, with partial RPC2 fallback) drivers. **Status: early
development.** It finds devices on the local network, keeps a list of them, shows live video
with sound, moves the cameras that have a motor and tells about events such as motion. For
XMEye/Sofia devices it also plays and downloads recordings and shows and changes the main
settings. Away from the local network it can reach XMEye devices through the maker's cloud
(experimental). The Dahua/Intelbras driver currently covers LAN discovery, live video with
sound, PTZ and events; recordings playback/download and the details/settings screens are not
implemented for it yet.

## Layout

| Crate | Role |
|---|---|
| `crates/device` | Vendor-neutral contract every driver implements |
| `crates/dvrip` | Xiongmai protocol |
| `crates/driver-xmeye` | `device` on top of `dvrip` |
| `crates/dahua` | Dahua/Intelbras protocols: HTTP CGI, RTSP, discovery, RPC2 |
| `crates/driver-dahua` | `device` on top of `dahua` |
| `crates/xmcloud` | XMEye cloud: a device by its serial number, from anywhere |
| `crates/media` | FFmpeg decoding, GPU with software fallback |
| `crates/audio` | Plays the sound of a camera |
| `crates/core` | Saved devices, sessions and reconnection, shared by every front end |
| `crates/secrets` | Passwords in the operating system's vault |
| `crates/scan` | Finds QR codes in camera pictures, for the phone apps |
| `crates/ui` | Slint interface |
| `apps/desktop` | Linux, macOS and Windows executable |
| `apps/android` | Android app |
| `tools/dvrip-sim` | Fake recorder for tests and benchmarks |
| `tools/dahua-sim` | Fake Dahua/Intelbras recorder, with selectable profiles |

`core`, `media` and `ui` must not know any vendor protocol. Only `ui` and `apps`
may depend on Slint.

New devices can be created for any protocol offered by the build. Manual entry has a
protocol choice when more than one driver is included; discovered devices and QR codes carry
the driver that matched them.

## Build

Needs Rust 1.95+, `nasm`, `clang`/`libclang`, `pkg-config` and, on Linux,
`libva-dev`, `libdrm-dev` and `libasound2-dev`.

```sh
scripts/build-ffmpeg.sh      # once: trimmed, static, LGPL-only FFmpeg
cargo build --release
target/release/caracal
```

Devices are saved in `caracal/devices.json` under the user's configuration folder, and
their passwords only in the system vault: Secret Service (GNOME Keyring, KWallet), macOS
Keychain, Windows Credential Manager or Android Keystore. Without a vault the app asks
for the password once per session.

To skip the device list, set `CARACAL_HOST`, `CARACAL_USER` and `CARACAL_PASSWORD`; an
argument (`caracal 1`) then starts with that channel enlarged. Click a camera to
enlarge it; then the wheel or a pinch zooms, dragging moves the picture and a double
click toggles the zoom. The arrow keys change page or camera, F11 is full screen and Esc
goes back. The list button chooses, orders and pages the cameras of each device.

The enlarged camera can also be heard (speaker button or M) and photographed in full
resolution (camera button or S). Pictures go to `Caracal` in the pictures folder or, on
Android 10 and newer, to the gallery.

Cameras that can move get a button with four arrows, which shows the controls: hold one
to move, and the number in the middle is the speed. A camera connected directly tells
whether it moves. Recorders accept the commands for any camera and do not know which ones
obey, so there the buttons stay hidden until you say so, once, in the settings of the
camera: the sliders next to it in the list of cameras. The same place has optical zoom, focus
and diagonal movement, which many cameras ignore. Cameras of the same model share these
settings, also across devices, except for those set to be different. If a camera is not
recognized, `cargo run -p nvr-dvrip --example ask` shows what it tells about itself.

"About the device", at the top of the list of cameras, and the settings of each camera show
how the device is set up. What the device does not tell, or tells in a way the app does not
know, is left out. What has a pencil can be changed in the device: the names of the cameras,
the video (only to what the device says it can do), the detection of motion and people, when
to record and its weekly schedule, the clock and what to do when the disk is full. Before a change, the app copies the
old settings to the folder `backups`, next to its list of devices, and without that copy it
changes nothing (the clock has none). Afterwards it reads them again, since some devices
accept a change and ignore it. "About the device" also restarts it, and saves whole copies
of the settings (names, video, detection and recording, but not the network or the users)
to `backups/<device>/whole copies`. To put one back, the app first shows the parts that
differ, and you choose which ones; what the device had is copied first, as before a change.
A copy only goes back to a device of the same model and number of channels.
"Advanced settings…" shows the rest as the text (JSON) the device keeps, for those who know
it. Only values can change there, each to one of the same kind; the app shows what changes
before writing, and copies and reads again as with any change.
`cargo run -p nvr-driver-xmeye --example details [camera]` prints the same.

With a camera enlarged, the clock button shows what the device recorded from it: a
calendar with the days that have recordings, and for the chosen day a timeline (blue
continuous, orange motion, red sensor) and the list of files. A file plays in the place of
the live picture, with pause, 10 seconds back or forward and 1× to 8×, and the next file
follows. Under it, the timeline of the day: touch it to go to a time, drag it to go along,
zoom from the whole day to 5 minutes (mouse wheel, two fingers or the buttons), and jump to
the previous or next motion. The device sends as fast as the app reads, so the app reads a little ahead of the pictures,
up to 8 MB, and asks for the next file a few seconds before the current one ends.

The arrow beside each file keeps it as an MP4 in the videos folder (`Caracal` in it; on Android, `Movies/Caracal` in the gallery). The video is kept as
the camera encoded it, so it costs little and loses nothing; the sound becomes AAC, which
MP4 players expect. The scissors under the picture keep only a part: drag its two ends in the
timeline, or set them where the picture is. A part may go across files, and leaves out what
was not recorded; it starts at the key frame the device sends for that time, a little before
or after. Files are downloaded one at a time, and the list shows how far it is.
If the device hangs up, it goes on from the last key frame; what is not finished is
removed.

To ask the device less, which counts more when it is far away: one logged-in connection is
kept for 10 seconds after a request, for the next one (settings only change on a
connection of their own); the video stops while the window is minimized or cannot be seen,
and the events go on; cameras that lost the device do not all try again at the same
moment; past months and days are asked once while the device is open.

While a device is open, a camera with something going on gets an orange outline that says
what it is, and the bell lists the latest events; click one to see its recording from 5
seconds before, or the button beside it to see the camera live. What the device is still
recording cannot be played yet, so the live picture stays. The device
does the detecting, so it has to be set up there. Hidden cameras do not count, and nothing
is received while the app is closed or, on Android, in the background.
`cargo run -p nvr-dvrip --example events` prints the events by the names the firmware gives
them.

The interface is in English and Portuguese, after the system or as chosen in the settings
(the sliders above the list of devices). To add a language, copy
`crates/ui/lang/pt/LC_MESSAGES/nvr-ui.po`, translate it and add its name to
`crates/ui/ui/settings.slint` and `crates/ui/src/language.rs`; a test finds missing texts.

Without a GPU the app draws on the CPU, which takes far more of it.

`RUST_LOG=nvr_ui=info` prints decoding statistics.

Adding a device also searches the local network for it. Recorders answer by broadcast to
UDP port 34569, so a firewall must let that in: Windows asks the first time, while on
Linux it may need a rule such as `sudo ufw allow 34569/udp`. The search does not cross
routers or VLANs; type the address in that case. `cargo run -p nvr-dvrip --example search`
shows the raw result.

`scripts/package.sh` then packs it for the system it runs on: `.deb` and `.tar.gz`, `.dmg`,
or a Windows installer (with Inno Setup). CI packs and opens the app from the package, on
pull requests only for Linux. For the three systems, start the workflow by hand (Actions >
CI > Run workflow); pushing a tag such as `v0.2.0`, equal to the version in `Cargo.toml`,
also leaves them in a draft release. The `.deb` needs Ubuntu 24.04 or Debian 13, the `.dmg` an
Apple silicon Mac with macOS 12. Nothing is signed yet, so macOS blocks the first start
(System Settings > Privacy & Security > Open Anyway) and Windows may warn.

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

Dahua/Intelbras recorders use HTTP/HTTPS Digest/Basic for CGI, RTSP for live video, UDP
37810 for discovery and optionally TCP 5000/37777 for the RPC2 fallback. Redirects from
HTTP to HTTPS are followed, and self-signed recorder certificates are accepted (encrypted
transport without certificate verification on the local network). This driver supports LAN
discovery, channels, live video with audio, PTZ/presets and events. Playing or downloading
recordings, the device/camera details screen and changing settings are not implemented for
Dahua/Intelbras yet (they remain XMEye/Sofia only). These protocols also do not encrypt video
or credentials, and repeated wrong logins can lock the account: use them on a trusted
network or a VPN, and never expose ports 80, 554, 5000, 37777 or 37810 to the internet. The
legacy binary protocol on 37777 is not implemented yet; devices without the HTTP CGI service
get only partial capabilities through RPC2 (identity, channels and RTSP live video). Event
names and which events a firmware sends for `codes=[All]` still need validation on real
devices; unknown event names are reported as `Other(name)` and may include internal device
events on some firmware. To try the ecosystem without hardware:

```sh
cargo run -p nvr-dahua-sim -- samples/main.h265 samples/sub.h265 9 15 --profile nvr --http 8080 --rtsp 8554 --rpc2 5000
cargo run -p nvr-dahua-sim -- samples/main.h265 samples/sub.h265 1 15 --profile modern --http 8081 --rtsp 8555 --rpc2 5001
cargo run -p nvr-dahua-sim -- samples/sub.h264 samples/sub.h264 2 15 --profile legacy --http 8082 --rtsp 8556 --rpc2 5002
cargo run -p nvr-dahua-sim -- samples/main.h265 samples/sub.h265 9 15 --profile rpc2 --rtsp 8557 --rpc2 5003
```

Like the XMEye simulator, the Dahua simulator requires real Annex-B main and sub clips
(`<main clip> <sub clip> [channels] [fps]`, or `--main-clip`/`--sub-clip` and `--channels` /
`--fps`); `scripts/make-samples.sh` generates `samples/` (the tiny files in
`crates/media/tests/data/` also work). The default command without flags uses
`channels=9`, `fps=15` and the 9-channel `nvr` profile (Cam 1 to Cam 9). Use `--channels N`
to change how many channels it exposes, and `--offline 8,9` to make specific 1-based
channels answer RTSP 404. By default it binds and advertises `127.0.0.1`, so it appears only
once in the app's search on the same computer. For other devices on the LAN, use
`--bind-ip 0.0.0.0 --advertise-ip <this computer's LAN IP>`. The default simulator user is
`admin` and password is `secret`. Audio is a per-channel G.711 tone (PCMA/PCMU) at 8 kHz.
Point the app at `127.0.0.1` with the HTTP port, or for the RPC2 profile at the RPC2 port
(the driver probes HTTP first and then falls back).

### Through the cloud

In the form of a device, *Also through the XMEye cloud* takes its cloud number, which is
the serial number on its label; connecting once on the local network fills it in. When
the address does not answer, the app then asks the maker's servers where the device is,
by that number alone, with no account and no key of the maker's app. Both ends then say
hello to each other at once, which opens a way through their routers. Where none opens,
as on many mobile networks, a server of the maker passes everything on: slower, and
through it devices send only the smaller stream, which the enlarged camera then shows.
The way that worked is tried first the next time.

On Android, *Read the QR code of the device* fills in the form from the code on its label.
Newer codes also hold the user and password, so do not share a picture of yours. Nothing
the camera sees is kept or sent, and connecting is up to you.

What goes through is DVRIP as on the local network, with the device's own user and
password, and no more protection: anyone on the way, the maker's servers included, could
see the video. Use a strong password. The servers belong to the maker and may change at
any time; a VPN is the sure way. Learned from
[xmeye-cloud](https://github.com/derivia/xmeye-cloud) (MIT, Lorran).

To try the cloud from the command line, set `CARACAL_SERIAL` (with or without
`CARACAL_HOST`). From the local network, `CARACAL_CLOUD_OUTSIDE=1` skips the local
addresses, as from elsewhere: on most routers that ends at the relay.

## Test and measure

```sh
scripts/check.sh             # what CI checks, tests included
cargo test -p nvr-secrets -- --ignored  # writes a test entry to your real vault
scripts/make-samples.sh      # needs a system ffmpeg with x264 and x265
cargo build --release --workspace
scripts/smoke.sh                       # opens the app and expects video
scripts/bench.sh samples/sub.h265      # 9 cameras
scripts/bench.sh samples/sub.h265 1    # 9 cameras plus one main stream
```

## To do later

- On Android, the back key leaves the app if a list of choices is open.
- Screens for the settings that only the advanced editor shows, which vary with the
  firmware. The idea is for them to be built dynamically, from what each device says it has.
- Signed packages, which need an Apple Developer account and a Windows certificate, and a
  signing key for Android.
- System notifications of events on the desktop, with the window minimized or only an icon in
  the system tray. Optional: the user turns them on.
- Notifications on Android, also optional. They need a service that stays connected in the
  background, with its permanent notice and battery use.
- Saving and deleting PTZ positions: for now the app only goes to those that exist.
- A queue of downloads, which can be paused and go on later.
- Cameras of different devices in the same grid.
- Splitting `crates/ui/src/devices.rs` and `player.rs`, little by little: when a feature
  touches a part, move that part out.
- Checking the Android app in CI, which needs the NDK and an FFmpeg for Android, once the
  quota allows.

### Considered and left out

- Going on when the thread of a decoder cannot start (`crates/core/src/live.rs`). It only
  happens when the system has run out of resources, and the network side would have to learn
  about it too, or it would hide the error and reconnect for ever.
- A limit to the PTZ orders waiting. They come from clicks, and dropping a stop would leave
  the camera moving.
- Less than 4 MB for a DVRIP message: it is already a fair limit for a connection.
- More lints, or a `rust-toolchain.toml`: `rust-version` and Clippy without warnings do.

## Licence

MIT. Binaries include FFmpeg (LGPL 2.1 or later) and Slint (royalty-free licence,
which requires attribution). The settings page credits them.
