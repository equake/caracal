# AGENTS.md

Instructions for coding agents working on Caracal. Read the relevant documents
before changing code.

## Before starting

- Check open issues with `gh issue list --state open`. Look for related work,
  existing decisions and scope that your change should cover.
- If your work resolves an open issue, link it in the pull request description
  with a closing keyword, for example `Closes #28`, so GitHub closes it when
  merged. If the work only advances an issue, use `Refs #28` and explain what
  remains.
- Read [the decisions](docs/decisions/README.md) before revisiting an approach
  that was deliberately left out. If the assumptions changed, update the
  decision record and explain why in the pull request.
- When changing driver capabilities, update the capability table in
  [README.md](README.md) and the relevant [protocol notes](docs/protocols/).
  Keep user-facing behavior in [the user guide](docs/user-guide.md).

## Architecture

| Crate or app | Role |
|---|---|
| `crates/device` | Vendor-neutral contract every driver implements |
| `crates/dvrip` | Xiongmai protocol |
| `crates/driver-xmeye` | `device` on top of `dvrip` |
| `crates/dahua` | Dahua/Intelbras protocols: HTTP CGI, discovery, RPC2 |
| `crates/driver-dahua` | `device` on top of `dahua` |
| `crates/onvif` | ONVIF: streams of a camera, its identity and discovery, for any brand |
| `crates/meari` | Meari cloud: the cameras of an Arenti account, from anywhere |
| `crates/driver-arenti` | Arenti/Laxihub: `device` on top of `onvif` and `rtsp`, and of `meari` away from home |
| `crates/rtsp` | RTSP client, Digest/Basic authentication, RTP depacketizers and tunnels shared by RTSP drivers |
| `crates/drivers` | The list of every driver: the only place that names them all |
| `crates/xmcloud` | XMEye cloud: a device by its serial number, from anywhere |
| `crates/ibcloud` | Intelbras Cloud: a device by its serial number, from anywhere |
| `crates/dhcloud` | Dahua Easy4IP cloud: a device by its serial number, from anywhere |
| `crates/media` | FFmpeg decoding, GPU with software fallback |
| `crates/audio` | Plays the sound of a camera |
| `crates/core` | Saved devices, sessions and reconnection, shared by every front end, with or without pictures: no FFmpeg |
| `crates/playback` | Live video and recordings decoded, and recordings kept as MP4: `core` and `media` together |
| `crates/secrets` | Passwords in the operating system's vault |
| `crates/scan` | Finds QR codes in camera pictures, for the phone apps |
| `crates/ui` | Slint interface |
| `apps/desktop` | Linux, macOS and Windows executable |
| `apps/android` | Android app |
| `tools/dvrip-sim` | Fake recorder for tests and benchmarks |
| `tools/dahua-sim` | Fake Dahua/Intelbras recorder, with selectable profiles |
| `tools/arenti-sim` | Fake Arenti/Laxihub camera: ONVIF and RTSP |

Rules:

- `core`, `media`, `playback` and `ui` must not know any vendor protocol.
- `core` and the drivers must not need FFmpeg, so that they serve without pictures.
- `scripts/check-layers.sh` checks these limits. See [the architecture](docs/architecture.md)
  for why they are there, how to add a brand and what another front end would need.
- In `ui`, keep only what is about the window. What another front end would also need goes to
  `core`, or to `playback` if it is about pictures or files of video.
- Only `ui` and `apps` may depend on Slint.
- Keep vendor protocol logic in protocol crates and put it behind the
  `crates/device` contract in driver crates.
- Report unsupported capabilities honestly (`None` or `Unsupported`); never
  pretend an operation succeeded.
- Passwords stay in the system vault, never in `devices.json`, logs, tests or
  documentation. Never log credentials, authorization headers or full QR
  payloads.
- For Dahua/Intelbras, never retry another transport after an authentication
  rejection; repeated wrong logins can lock the account. Follow the transport
  rules in the [Dahua/Intelbras protocol notes](docs/protocols/dahua-intelbras.md).
- New devices can be created for any protocol offered by the build. Manual
  entry has a protocol choice when more than one driver is included; discovered
  devices and QR codes carry the driver that matched them.

## Commands

```sh
scripts/build-ffmpeg.sh      # once: trimmed, static, LGPL-only FFmpeg
cargo build --release
scripts/check.sh             # canonical check: fmt, clippy -D warnings, tests, release build, mobile checks
cargo test -p nvr-secrets -- --ignored  # WARNING: writes a test entry to the real vault
```

Run `scripts/check.sh` before handing off work when the environment supports it.
Detailed platform builds, packaging, tests, simulators and debugging commands
are in the [development guide](docs/development.md).

## Conventions

- Rust 2024, `rust-version = "1.95"` in `Cargo.toml`, and locked dependencies in
  CI (`--locked`).
- Formatting and Clippy must pass; warnings are denied.
- Keep changes consistent with the surrounding code. Do not add a toolchain pin
  or extra lints unless the decision in `docs/decisions/README.md` is revisited.
- Update translations in `crates/ui/lang/pt/LC_MESSAGES/nvr-ui.po` when adding
  interface text, and add new languages in `crates/ui/ui/settings.slint` and
  `crates/ui/src/language.rs`. A test finds missing texts.
- Update capability documentation when a driver gains or loses a feature, but
  keep protocol detail in `docs/protocols/` instead of duplicating it in the
  README or user guide.
- Keep internal refactors small and behavior-preserving, especially in
  `crates/ui/src/devices.rs` and `player.rs` (see issue #36).

## Documentation map

- [README](README.md): project overview, capabilities and quick start.
- [User guide](docs/user-guide.md): using the app.
- [Architecture](docs/architecture.md): the pieces, their limits and how to change them.
- [Development guide](docs/development.md): builds, tests, simulators and debugging.
- [Protocol notes](docs/protocols/): protocol behavior and implementation notes.
- [Decisions](docs/decisions/README.md): alternatives deliberately left out.
- [Issues](https://github.com/equake/caracal/issues): planned work and known tasks.
