# Yoosee / Gwell (RTSP + ONVIF)

Status: local support implemented in `crates/yoosee` (protocol), `crates/driver-yoosee`
(driver) and `tools/yoosee-sim` (fake camera), over the shared RTSP client in
`crates/rtsp`. **Not validated on real hardware by this project yet.** The facts come
from public reverse engineering of the Yoosee app and of owned cameras, listed under
References.

## What is supported

| Item | Value |
|---|---|
| RTSP port | TCP 554 |
| Main stream path | `/onvif1` |
| Sub stream path | `/onvif2` |
| Authentication | HTTP Digest, user `admin`, realm `HIipCamera` |
| Password | the RTSP/NVR password set in the Yoosee app, not the cloud account password |
| Video | H.264 or H.265 |
| Audio | G.711 A-law (PCMA), 8 kHz or 16 kHz depending on firmware |
| ONVIF port | TCP 5000, `GetDeviceInformation` answered without authentication on the tested firmware |

The password is created in the Yoosee app under *Settings → NVR Connection* (also
labelled *Connect NVR*); some firmware ships with RTSP off until that screen is used.
The driver verifies the login with a DESCRIBE and reads the model and firmware from
ONVIF when the camera answers; neither ONVIF nor the model is required for video.

Media is requested interleaved on the RTSP TCP connection first. Firmware that refuses
that (HTTP 461, or a SETUP answer with UDP ports) is tried again with RTP over UDP; the
client binds an even RTP port and the RTCP port after it. Some firmware answers the
interleaved SETUP with a `Transport` header without `/TCP`; the client accepts it.

## Limits and firmware quirks

- **RTSP locked until the cloud handshake (405).** Some newer firmware (33.00.x)
  answers `405 Method Not Allowed` to every RTSP request, and keeps ONVIF closed,
  until it has finished an encrypted connection with the maker's servers after each
  boot. The driver reports a protocol error naming the 405; the camera must be allowed
  internet access for that handshake once, or the RTSP password must be set again in
  the app.
- **No PTZ, events, recordings or settings.** On the firmware tested the camera
  advertises ONVIF events, PTZ and imaging, but they do not work; PTZ, SD-card
  playback and most settings only travel over the cloud P2P session described in
  [the cloud notes](yoosee-cloud.md). The driver leaves those capabilities as `None`
  instead of guessing.
- **No LAN discovery yet.** ONVIF WS-Discovery did not answer on firmware 32.01.37.
  Older Gwell cameras answer a UDP broadcast on port 8899, and IoTVideo cameras use
  UDP 8900–8913, but neither is implemented here. Enter the address by hand.
- **Single channel.** These are cameras; the driver exposes channel 0 only.
  A multi-lens camera may present its second lens as another channel on some
  firmware, which is not mapped yet.
- **Firmware variation.** The tested camera sent H.264 Main at 15 fps for both
  streams with G.711 A-law at 16 kHz while ONVIF advertised 8 kHz; another reported
  firmware 32.01.37 had ONVIF answered without login while PTZ still did not work.
  Treat model and capabilities as model-specific.
- **UDP and NAT.** UDP media needs both ports reachable; where only TCP is routed,
  use a firmware that accepts interleaved TCP.

## Cloud

Access through the Yoosee/Gwell cloud is not implemented: see
[the cloud notes](yoosee-cloud.md) and the decision in
[decisions](../decisions/README.md#yoosee-cloud-access).

## References

- [TianEye](https://github.com/andrewloable/TianEye) (MIT): static analysis of the
  Yoosee app 6.46.1 and notes from one tested IoTVideo camera.
- [victorbillyph/Yoosee-camera-documentation](https://github.com/victorbillyph/Yoosee-camera-documentation)
  (MIT): local RTSP/ONVIF paths and ports.
- [yoosee-local](https://github.com/adilsonenes/yoosee-local): RTSP password and
  cloud-locked boot behavior of firmware 33.00.x.
- [Yoosee: how to connect the camera with NVR](https://yoosee.app/how-to-connect-the-camera-with-nvr/)
  and [Yoosee RTSP URL and NVR setup](https://www.lookoutnvr.com/cameras/yoosee):
  RTSP password screen and stream paths.
- [Yoosee cameras in Home Assistant](https://business.yoosee.com/blog/yoosee-home-assistant-setup):
  ONVIF port and credentials.
