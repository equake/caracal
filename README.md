# Caracal

Light client for DVRs and NVRs, with XMEye/Sofia (Xiongmai, DVRIP protocol),
Dahua/Intelbras (HTTP CGI + RTSP, with partial RPC2 fallback) and Yoosee/Gwell
(RTSP + ONVIF) drivers. **Status: early development.**

Caracal finds devices on the local network, keeps a list of them, shows live video
with sound, moves cameras that have a motor and reports events such as motion.
It runs on Linux, macOS, Windows and Android.

## Capabilities

| Capability | XMEye/Sofia | Dahua/Intelbras | Yoosee/Gwell |
|---|---|---|---|
| LAN discovery | Yes | Yes | Not implemented yet |
| Live video with sound | Yes | Yes | Yes |
| PTZ and presets | Yes | Yes | Not implemented yet |
| Events | Yes | Yes; event behavior still needs validation on real devices | Not implemented yet |
| Recording playback and download | Yes | Yes, on LAN; real-device validation pending | Not implemented yet |
| Device and camera details/settings | Yes | Not implemented yet | Not implemented yet |
| Access through the maker's cloud | Experimental (XMEye) | Experimental (Intelbras Cloud, Easy4IP) | Not implemented |

Yoosee/Gwell live video needs the RTSP/NVR connection password set in the Yoosee
app and has not been tested on real hardware by this project yet; see the
[protocol notes](docs/protocols/yoosee.md).

Manual entry lets you choose a protocol when the build includes more than one
driver. Discovered devices and QR codes carry the driver that matched them.

See the [user guide](docs/user-guide.md) for controls, settings, recordings,
events, cloud access and security details.

## Build and run

Needs Rust 1.95+, `nasm`, `clang`/`libclang`, `pkg-config` and, on Linux,
`libva-dev`, `libdrm-dev` and `libasound2-dev`.

```sh
scripts/build-ffmpeg.sh      # once: trimmed, static, LGPL-only FFmpeg
cargo build --release
target/release/caracal
```

The [development guide](docs/development.md) covers Android builds, packaging,
releases, tests, simulators and debugging.

## Security and privacy

Devices are saved in `caracal/devices.json` under the user's configuration
folder. Passwords are stored only in the operating system's vault: Secret
Service (GNOME Keyring, KWallet), macOS Keychain, Windows Credential Manager or
Android Keystore. Without a vault, the app asks for the password once per
session.

DVRIP and the experimental XMEye cloud do not encrypt traffic. Use them on a
trusted network or a VPN, and never expose port 34567 to the internet.

Dahua/Intelbras use HTTP/HTTPS with Digest/Basic authentication and RTSP for
live video. Authentication and RTSP do not encrypt traffic by themselves. Some
recorders offer HTTPS; Caracal follows HTTP-to-HTTPS redirects and accepts
self-signed recorder certificates. That encrypts the transport, but without
verifying the recorder's identity, so keep these devices on a trusted
network/VPN. Repeated wrong logins can lock the account. Never expose the
recorder's service ports to the internet.

Yoosee/Gwell cameras use RTSP with HTTP Digest for live video and ONVIF on port
5000 to read their model. Neither encrypts traffic. Set the RTSP/NVR password in
the Yoosee app (not the account password), keep the camera on a trusted network or
VPN, and never expose ports 554 and 5000 to the internet. Some firmware refuses
RTSP until it finishes its own cloud connection after boot.

Cloud access is experimental and passes through the maker's servers, which can
see the unencrypted traffic. Use a strong password and prefer a VPN. See the
[user guide](docs/user-guide.md#security-and-network) for details. Yoosee/Gwell
cloud access is not implemented.

## Documentation

- [User guide](docs/user-guide.md): using the app, devices, recordings, events, cloud and security.
- [Development guide](docs/development.md): builds, packaging, tests, simulators and debugging.
- [Protocol notes](docs/protocols/): XMEye/Sofia, Dahua/Intelbras and Yoosee/Gwell details.
- [Decisions](docs/decisions/README.md): alternatives deliberately left out.
- [Open issues](https://github.com/equake/caracal/issues): planned work and known tasks.
- [AGENTS.md](AGENTS.md): workspace architecture and instructions for coding agents.

## Licence

MIT. Binaries include FFmpeg (LGPL 2.1 or later) and Slint (royalty-free licence,
which requires attribution). The settings page credits them.
