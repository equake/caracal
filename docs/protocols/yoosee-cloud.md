# Yoosee / Gwell cloud: research status

Status: **research only, not implemented.** No account, credential, key of the maker's
app or captured payload is used by Caracal. The local RTSP/ONVIF path is in
[docs/protocols/yoosee.md](yoosee.md). This page records what public analysis has
found and what would have to be confirmed before any cloud support exists.

## Two camera families

The Yoosee app (6.46.1, package `com.yoosee`) carries two P2P SDKs:

| Family | Device ID | Discovery | Native stack |
|---|---|---|---|
| Legacy Gwell | below 2^32 (fewer than 10 digits) | UDP broadcast 8899 | `libgwmediaplayer` / `libp2pav` |
| IoTVideo | above 2^32 (10+ digits) | UDP 8900–8913 | `libiotvideomulti` (Tencent IoTVideo) |

Both use a `gute` frame family over KCP/UDP (and TCP relays): 24-byte header, XOR
checksum, RC5-32 in 8-byte blocks, three routes (LAN, NAT-traversed P2P, relay).
Control and media (video, PTZ, SD playback, settings) travel inside that P2P session;
RTSP is only switched on by the app for NVR use.

## The authentication difference

- **IoTVideo:** the session certification key is derived from the cloud-issued access
  token (a 64-byte blob; the key is at offset 0x30). The device password alone is not
  enough to open the P2P session. A password-driven LAN check exists
  (`iv_check_set_lan_device_pwd`, sent with header-derived mode-1 obfuscation), but
  whether it opens media/control without a token is unconfirmed and needs a capture.
  The cloud HTTP API (`openapi-iot.cloudlinks.cn`) signs requests with HMAC-SHA1,
  keyed before login by an anonymous key embedded in the app and after login by the
  access token; the app ID and key are the maker's.
- **Legacy Gwell:** the on-wire P2P password is a 32-bit value computed from the
  device password alone (MD5, four words folded modulo 999999999, XOR table in the
  library). A local P2P session with just the device password looks plausible, but
  the RSA key exchange and the handshake bytes were not confirmed on hardware.

## Why cloud access is not implemented

1. **No route found with only the serial number and the device's own password**, as
   XMEye, Intelbras Cloud and Easy4IP have. Reaching an IoTVideo camera through the
   cloud requires a cloud token issued after an account login.
2. **Account and app identity.** The cloud API needs a Yoosee account and signs
   requests with the app ID and key embedded in the official app; this project's
   rule is that passwords stay in the user's vault and app identities are not
   extracted or reused. Reading them from the APK was analysis, not an integration
   path.
3. **Unconfirmed wire format.** The frame layout and handshake above come from static
   analysis of the app and one camera, not from a confirmed capture of a live session.
   Service discovery hosts, NAT signalling and the media push protocol are not
   validated.
4. **Terms and licences.** The app and its SDKs are proprietary; reverse engineering
   or impersonating the service would need its own review. This page is not legal
   advice.

## What could be done next

- **On the LAN, with a camera of each family:** confirm the legacy-Gwell password
  derivation and session on owned hardware; capture IoTVideo LAN traffic to find out
  whether the LAN-password check opens a token-free session. That would give PTZ,
  settings and SD playback locally without touching the cloud (currently only RTSP
  works).
- **Through the cloud:** only with a user-provided test account and captures, and a
  decision on whether an account login is acceptable at all. Unlike Intelbras Cloud
  and Easy4IP, none of the public analysis shows a cloud route that works from the
  serial number alone.

Any captures from real devices stay out of the repository; never commit device IDs,
serial numbers, passwords or keys.

## References

- [TianEye](https://github.com/andrewloable/TianEye) (MIT), docs: `protocol.md`,
  `protocol-iotvideo.md`, `protocol-gwell.md`, `cloud-redirect.md`,
  `direct-control.md`, `camera-control.md`, `alarm-delivery.md`.
- [yoosee-local](https://github.com/adilsonenes/yoosee-local): boot-time cloud
  handshake and RTSP lock behavior.
