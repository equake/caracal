# Xiongmai / XMEye / Sofia (DVRIP)

Status: protocol notes and field observations. No implementation guidance is
included here; this document describes the protocol, its behavior, and its
strengths and limitations.

## Overview

Xiongmai (雄迈科技) produces OEM boards and firmware used by many budget IP
cameras, DVRs, NVRs and hybrid recorders (HVRs). The device-side firmware
family is commonly called **Sofia**, the mobile/cloud application family is
**XMEye/iCSee**, and the web interface often identifies itself as
**NetSurveillance**. The local control protocol is called **DVRIP** (Digital
Video Recorder Interface Protocol) and runs over TCP port **34567**.

Names in this document:

- **DVRIP/Sofia**: the TCP 34567 protocol described here.
- **XMEye / iCSee**: client applications and cloud services commonly used
  with these devices.
- **NetSurveillance**: a common branding/title on the device web UI and NVR
  client software.
- **HVR**: hybrid recorder supporting analogue and IP channels.

The “DVRIP” name is also used by other unrelated protocols; this document
covers only the Xiongmai/Sofia family identified by:

- TCP port 34567 for control and native media;
- UDP port 34569 for LAN discovery;
- XMEye, iCSee, NetSurveillance, NVMS7000 or similar apps/UI;
- firmware/device strings such as `IPC_`, `NVR_`, `XM530`, `XM550`,
  `HI3516`, `HI3518`, or NetSurveillance web pages;
- RTSP paths such as `/user=...&password=...&channel=N&stream=S.sdp`.

Some OEM-branded devices, including older Intelbras IP camera lines, use
Xiongmai firmware and expose the same port 34567 / NetSurveillance behavior.

## Strengths and weaknesses

### Strengths

- **Simple transport**: plain TCP with a fixed 20-byte header and JSON bodies
  for control, configuration, PTZ and alarms. Easy to inspect and implement
  without proprietary SDKs.
- **Widely deployed**: the same protocol family covers many Xiongmai OEM
  cameras, DVRs, NVRs and HVRs.
- **Rich feature surface** beyond video: device info, channel titles,
  configuration reads/writes, PTZ and presets, alarm/event push, storage
  status, detection and recording configuration.
- **Native push events**: persistent alarm subscription delivers motion,
  video loss, blind/tamper and other events in real time without polling.
- **Native live media**: carries H.264, H.265 and MJPEG video plus G.711
  A-law/μ-law audio over the same protocol family, with main and extra
  streams per channel.
- **LAN discovery**: simple unauthenticated UDP broadcast discovery, no cloud
  required.
- **Companion interfaces**: many devices also expose standard RTSP on 554 and
  HTTP/JPEG snapshots, which can be used for probing, screenshots, or as a
  live fallback when native media is unavailable.
- **Multi-channel recorders**: one network endpoint exposes all channels,
  channel names, per-channel PTZ and per-channel alarm events.
- **Works offline**: local control, video and events do not depend on the
  XMEye cloud, provided the device is reachable on the LAN.

### Weaknesses

- **No complete public specification**: most command IDs, JSON field names
  and media markers are reverse-engineered/community knowledge. No official
  open protocol document exists.
- **No transport encryption by default**: control and native media traffic
  are plaintext TCP; the password digest is obfuscation, not encryption.
- **Undocumented encrypted session variant**: newer firmware/app versions can
  negotiate an encrypted session using `CMD_1413`/`CMD_1414` (RSA public key
  or a fixed binary blob) and encrypted payloads. The cipher/key exchange is
  not fully documented, and some features may silently no-op on plaintext
  sessions.
- **Firmware variability**: message support, JSON field names, event names,
  PTZ command spellings, snapshot paths, codecs and channel numbering differ
  across models and firmware versions.
- **Misleading success codes**: some commands (especially PTZ) return
  `Ret=100` even when the action is not physically executed, or when the
  channel has no motor.
- **Fragile probing**: unknown request/config names can make some devices hang
  up the connection; a fresh connection per probe is often needed.
- **Large/slow config blocks**: blocks such as the full `Detect` table can be
  ~155 KB and time out; per-channel subsections must be addressed directly.
- **Channel slot ambiguity**: recorder `ChannelNum` includes empty/offline
  slots; discovering which channels actually have cameras requires probing.
- **Inconsistent channel bases**: native control is mostly 0-based; RTSP and
  some snapshot endpoints are 1-based; legacy snapshot paths are 0-based.
- **Unreliable event metadata**: event names vary, missing status fields
  occur, some firmwares do not ACK alarm subscription, and event-to-channel
  mapping varies.
- **Security risks in the ecosystem**: weak/default credentials and
  cloud/P2P enabled by default are common on budget devices; discovery has no
  authentication and accepts spoofable replies.
- **Limited official client features**: cloud P2P, playback search and some
  management features are proprietary/undocumented and vary widely.

## Transport and framing

### TCP connection

- Default control/media port: **34567**.
- Framing is transport-agnostic in principle (any reliable byte stream), but
  native devices use plain TCP.
- Connections can carry request/reply traffic, live media streams, alarm
  pushes, or a mix of replies and asynchronous pushes. A connection can be
  dedicated to a long-lived stream or event subscription.

### Packet header

20 bytes, little-endian fields:

| Offset | Size | Meaning |
|---:|---:|---|
| 0 | 1 | Magic byte `0xFF` |
| 1 | 1 | Request/response flag (requests use `0x00`; responses may set `0x01`) |
| 2 | 2 | Reserved/padding |
| 4 | 4 | Session ID, u32 LE |
| 8 | 4 | Sequence number, u32 LE |
| 12 | 2 | Reserved/padding |
| 14 | 2 | Message ID, u16 LE |
| 16 | 4 | Body length, u32 LE |
| 20 | N | Body bytes |

- Reply message ID is normally request ID + 1.
- Body length is exact; a parser should cap it to a sane maximum to avoid
  memory exhaustion from malformed packets.
- JSON bodies conventionally end with `\n\0` (newline + NUL) and may contain
  additional padding; trim trailing whitespace/NUL bytes before JSON parsing.
- Session ID in JSON is a hex string, e.g. `"0x0000002A"`.
- Sequence numbers increment per outgoing message and wrap.
- Replies and pushes can arrive interleaved; callers waiting for a specific
  reply ID must ignore/queue unrelated messages.

## Password digest (Sofia hash)

Login does not send the plaintext password. The client computes:

1. `md5 = MD5(password)` (16 bytes).
2. Split the 16 bytes into eight adjacent 2-byte pairs.
3. Sum the two bytes of each pair as integers and take modulo 62.
4. Map through the alphabet:
   `0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz`
5. Concatenate the eight characters.

Known test vector:

- `sofia_hash("") == "tlJwpbo6"`.

This digest is an obfuscation mechanism; it does not encrypt the session or
protect traffic on the wire.

## Message IDs

| ID | Direction | Purpose |
|---:|---|---|
| 1000 | C -> D | Login; reply 1001 |
| 1006 | C -> D | Keepalive; reply 1007 |
| 1020 | C -> D | Runtime queries (`SystemInfo`, `StorageInfo`, `WorkState`, etc.); reply 1021 |
| 1040 | C -> D | Write config block / `OPMachine` actions; reply 1041 |
| 1042 | C -> D | Read config block/name; reply 1043 |
| 1048 | C -> D | Channel titles; reply 1049 |
| 1360 | C -> D | Capabilities/functions; reply 1361 |
| 1400 | C -> D | PTZ command; reply 1401 (often not awaited) |
| 1410 | C -> D | Start live stream (`OPMonitor Start`) |
| 1412 | D -> C | Live media data frames |
| 1413 | C -> D | Claim monitor channel / encryption handshake; reply 1414 |
| 1500 | C -> D | Subscribe to events; reply 1501 |
| 1504 | D -> C | Pushed alarm event |
| 1530 | UDP C -> D/broadcast | Discovery request |
| 1531 | UDP D -> broadcast | Discovery response |

The IDs and field names are community/field knowledge; firmware revisions
differ in which requests they support and how they answer.

## Login and session

Login request body (JSON, padded `\n\0`):

```json
{
  "EncryptType": "MD5",
  "LoginType": "DVRIP-Web",
  "UserName": "admin",
  "PassWord": "<sofia_hash(password)>"
}
```

Response fields:

- `Ret`: result code. `100` and `515` are treated as success. Login failures
  observed in the wild include `101`, `106`, `203`; other codes indicate
  account/device rejection or other errors.
- `SessionID`: required, hex string (`0x........`), assigned by the device.
- `ChannelNum`: number of channels (some firmware includes empty slots).
- `DeviceType`: model/type string, e.g. `HVR`, `NVR`, `IPC`, etc.
- `AliveInterval`: keepalive interval in seconds (often around 20 s).
- Some firmware appends a space to JSON key names (for example
  `"DeviceType "`), so readers should tolerate both forms.

Keepalive:

```json
{"Name":"KeepAlive","SessionID":"0x0000002A"}
```

- Send on message 1006 at roughly half the advertised `AliveInterval`.
- Keepalive replies are 1007.
- Long-lived media/event connections should keep the session alive or the
  device may close it.

Session ID handling:

- Initial login uses session `0` in the binary header.
- Subsequent packets carry the assigned session in the binary header and in
  JSON `SessionID`.
- Reconnecting creates a new session; old sessions expire.

## Request/reply conventions

Generic request JSON envelope:

```json
{
  "Name": "<request-name>",
  "SessionID": "0x0000002A",
  "<request-name>": { "... optional body ..." }
}
```

- Result check: `Ret` values `100` and `515` (or a missing `Ret`) are treated
  as success by existing clients; other values are errors.
- Some requests reply with the payload under a key matching `Name`; others
  return a nested object or list.
- Timeouts vary by request: ~10 s for config/runtime queries, shorter for PTZ
  acknowledgements, ~60 s for idle event connections.
- Unknown request/config names may terminate the connection on some firmware.
  Probing tools often open a new connection for each unknown name.

Useful requests:

| Name | ID | Response shape / notes |
|---|---|---|
| `SystemInfo` | 1020 | Device/firmware/serial fields; `SystemInfo.HardWare` often gives hardware/model info |
| `StorageInfo` | 1020 | Disk/partition list (runtime block; not config get) |
| `WorkState` | 1020 | Runtime channel/work state |
| `ChannelTitle` | 1048 | `ChannelTitle: [String, ...]`; may be unsupported/empty on some firmware |
| `SystemFunction` | 1360 | Capabilities; nested `OtherFunction` (PTZ flags) and `AlarmFunction` (detection flags) |
| `Uart.PTZPreset` | 1042 | `Uart.PTZPreset: [[{"Id": n}, ...]]`, one list per channel |
| arbitrary names | 1020/1040/1042/1360 | Read/write tables and runtime blocks |

## Configuration and runtime queries

Command IDs are block-specific:

- **Runtime queries use 1020** (`SystemInfo`, `StorageInfo`, `WorkState`, and
  similar runtime data). Asking a runtime block through config get (`1042`)
  can return `Ret=607`.
- **Capabilities use 1360** (`SystemFunction`). Examples of nested info:
  - `SystemFunction.OtherFunction` — PTZ-related flags such as
    `SupportPTZDirectionControl`, `SupportPTZTour`, `SupportPtzIdleState`,
    `SupportResumePTZState`.
  - `SystemFunction.AlarmFunction` — detection capabilities such as
    `MotionDetect`, `HumanDetectionDVR`, `HumanDectionNVRNew` (sic), and
    `FaceDetect`.
- **Config blocks use 1042 (`CONFIG_GET`) and 1040 (`CONFIG_SET`)**.
  Set request shape:

  ```json
  {
    "Name": "<block>",
    "SessionID": "0x0000002A",
    "<block>": { "... value ..." }
  }
  ```

Known blocks and quirks:

| Block | Notes |
|---|---|
| `General` | General device configuration |
| `Record` | Per-channel array; `RecordMode` values include `ClosedRecord`, `ManualRecord`, `ConfigRecord` |
| `Detect` | Per-channel detection config; full block can be ~155 KB and time out on some recorders |
| `Detect.MotionDetect.[channel]` | Per-channel motion detection subsection |
| `Detect.HumanDetectionDVR.[channel]` | Per-channel human detection subsection |
| `Detect.FaceDetection.[channel]` | Per-channel face detection subsection |
| `Simplify.Encode` | Encoder configuration (compression, resolution, etc.); on some HVRs digital-channel encode settings live on the remote IPC, not the recorder |
| `Uart.PTZPreset` | Preset list per channel |

- Prefer per-channel subsections over reading/writing the entire `Detect`
  block.
- Some runtime/storage blocks return `Ret=607` or time out on certain HVR
  firmware; treat them as optional and avoid tight retry loops.
- Reboot uses `OPMachine` on message 1040:

  ```json
  {"Name":"OPMachine","SessionID":"0x0000002A","OPMachine":{"Action":"Reboot"}}
  ```

  The device may drop the connection immediately.

## Native live video and audio

### Opening the stream

Native live media uses a dedicated connection/session.

1. Claim monitor channel: message **1413** with an `OPMonitor` body:

   ```json
   {
     "Action": "Claim",
     "Parameter": {
       "Channel": 0,
       "CombinMode": "NONE",
       "StreamType": "Main",
       "TransMode": "TCP"
     }
   }
   ```

   Wait for reply 1414 (successful `Ret` or newer handshake payload).

2. Start stream: message **1410**:

   ```json
   {
     "Name": "OPMonitor",
     "SessionID": "0x0000002A",
     "OPMonitor": {
       "Action": "Start",
       "Parameter": {
         "Channel": 0,
         "CombinMode": "NONE",
         "StreamType": "Main",
         "TransMode": "TCP"
       }
     }
   }
   ```

Parameters:

- `Channel`: **0-based** in native control.
- `StreamType`: `Main` or `Extra1` (additional extra streams may exist).
- `TransMode: TCP`: media arrives in message 1412 bodies on the same TCP
  connection (not a separate UDP stream).
- CombinMode values such as `NONE` or `CONNECT_ALL` appear in captures.
- The device may accept the request and then send nothing if stream slots are
  exhausted. Media reads need a timeout so dead/idle streams can reconnect.
- Closing the TCP connection ends the stream.

### Media frame format inside message 1412

Message bodies carry a byte stream with frame boundaries unrelated to packet
boundaries. A frame may span multiple 1412 messages. Frames begin with
`00 00 01 <type>`:

| Type | Meaning | Header length | Payload length |
|---|---|---:|---|
| `FC` | Key frame | 16 | u32 LE at offset 12 |
| `FE` | Key frame (alternate marker) | 16 | u32 LE at offset 12 |
| `FD` | Delta frame | 8 | u32 LE at offset 4 |
| `FA` | Audio | 8 | u16 LE at offset 6 |
| `F9` | Info/metadata | 8 | u16 LE at offset 6 (ignored) |

Video frame headers include codec/rate hints (bytes 4/5), but the payload is
more reliable for codec detection:

- starts with `FF D8` -> MJPEG;
- Annex-B NAL types for H.265 VPS/SPS/PPS/AUD -> H.265;
- Annex-B NAL types for H.264 slice/SPS/PPS/AUD -> H.264;
- otherwise fall back to the header hint (low nibble `3` suggests H.265,
  else H.264).

Delta frames before the first key frame cannot be decoded and are dropped.
Some streams repeat SPS/PPS with key frames; parsers should handle Annex-B
parameter sets and key-frame detection.

Robust parsers:

- resynchronize to the next `00 00 01` marker with type >= `0xF9` after a
  bogus length or corruption;
- keep a 3-byte tail when scanning across message boundaries;
- cap single frames (observed implementations use 8 MiB) and bodies (4 MiB)
  against malformed lengths.

### Audio

`FA` frames:

- byte 4: codec selector; value `10` means μ-law, otherwise A-law;
- byte 5: sample-rate index (1-based): observed table
  `[4000, 8000, 11025, 16000, 20000, 22050, 32000, 44100, 48000]`,
  defaulting to 8000;
- bytes 6..8: payload length u16 LE;
- payload: G.711 bytes (PCMA/PCMU).

Typical streams carry 8 kHz G.711 audio alongside video.

## RTSP live stream and HTTP snapshots

These companion interfaces are common on Xiongmai devices and are useful for
codec probing, fallback media, snapshots and checking which channel slots have
cameras.

### RTSP

Observed working URL format:

```
rtsp://<host>:<rtsp_port>/user=<user>&password=<secret>&channel=<N>&stream=<S>.sdp
```

- Default RTSP port: **554**.
- `channel` is **1-based**.
- `stream=0.sdp` = main stream; `stream=1.sdp` = sub/extra stream.
- Both the plaintext password and the `sofia_hash` password have been accepted
  in the `password=` query parameter on tested firmware; wrong/empty
  credentials returned `401`.
- Some firmware also supports RTSP Digest authentication (`DESCRIBE` returns
  `401` with a `realm`/`nonce`, and a second request with an `Authorization:
  Digest ...` header succeeds).
- `DESCRIBE` SDP parsing:
  - `a=rtpmap` under `m=video` reports `H264`, `H265`, or sometimes `HEVC`
    (treat `HEVC` as H.265), generally with `90000` clock.
  - `m=audio` commonly reports `PCMA/8000` (G.711 A-law); other codecs may
    appear on other models.
- A real device can emit H.265 on both main and sub streams; clients must
  support H.265/HEVC decoding. Some browsers cannot decode HEVC via HLS/MSE,
  which is a client limitation, not a device/protocol limitation.
- RTSP is independent from the TCP 34567 control session; a failure/closure of
  one should not affect the other.

Manual probe:

```
ffprobe -rtsp_transport tcp \
  "rtsp://<host>:554/user=<user>&password=<secret>&channel=1&stream=0.sdp"
```

Check codec, resolution and audio codec. Use `stream=1.sdp` for the sub
stream.

### HTTP snapshots

Observed snapshot endpoints (tried in order by the reference integration):

```
/webcapture.jpg?command=snap&channel=<N1>&user=<user>&password=<sofia_hash>
/webcapture.jpg?command=snap&channel=<N1>
/snap.jpg?channel=<N0>
/web/cgi-bin/hi3510/snapPicture.cgi?chn=<N0>
/cgi-bin/snapshot.cgi?chn=<N0>&q=0
```

Numbering/quirks:

- `/webcapture.jpg` uses **1-based** channel numbers and accepts username +
  `sofia_hash` as query parameters; there is also an unauthenticated form for
  devices without passwords.
- Legacy fallback paths use **0-based** channel numbers (`chn=`/`channel=`).
  On tested firmware channel 0 could fall through and duplicate channel 1.
- Responses are JPEG. Some firmware returns tiny placeholder icons (e.g.
  36×25) through `/snap.jpg`; validate `FF D8` magic and JPEG dimensions
  (e.g. require at least 320×240) before accepting a frame.
- Cache the first path that returns a valid JPEG.
- Snapshot probing per channel is also a practical way to discover which
  channel slots actually have cameras, since `ChannelNum` often includes
  empty/unconfigured slots.

## PTZ and motors

### Control commands

PTZ uses message **1400** with `Name: "OPPTZControl"`:

```json
{
  "Name": "OPPTZControl",
  "SessionID": "0x0000002A",
  "OPPTZControl": {
    "Command": "DirectionUp",
    "Parameter": {
      "AUX": {"Number": 0, "Status": "On"},
      "Channel": 0,
      "MenuOpts": "Enter",
      "POINT": {"bottom": 0, "left": 0, "right": 0, "top": 0},
      "Pattern": "SetBegin",
      "Preset": 65535,
      "Step": 5,
      "Tour": 0
    }
  }
}
```

Key semantics:

- `Channel` is **0-based**.
- Movement continues until stopped by sending the same direction with
  `Preset: -1`.
- Start marker: `Preset = 65535`; stop marker: `Preset = -1`.
- Speed: `Step` clamped to 1..8.
- Go to preset: `Command: "GotoPreset"`, `Preset: <number>`.
- Preset numbers in reference integrations use 0–255.
- Command names observed/documented:
  - `DirectionUp`, `DirectionDown`, `DirectionLeft`, `DirectionRight`
  - diagonal forms `DirectionLeftUp`/`DirectionLeftDown`/`DirectionRightUp`/
    `DirectionRightDown` and alternates `DirectionUpLeft`/`DirectionUpRight`/
    `DirectionDownLeft`/`DirectionDownRight`
  - `ZoomTele` and `ZoomTile` (sic; both appear in references — verify per
    firmware) for zoom in
  - `ZoomWide` for zoom out
  - `FocusNear`, `FocusFar`, `AutoFocus`
  - `IrisBig`/`IrisSmall` (also `IrisLarge`/`IrisSmall` in some references)
  - `SetPreset`, `ClearPreset`, `GotoPreset`, `Stop`
- Firmware command spelling varies; clients may need alias probing.

### Responses and capability detection

- Replies are message 1401.
- Many devices do not ACK PTZ commands; others answer `Ret=100` even for
  cameras/channels that have no motor or do not execute the command.
- For a single-camera device, `SystemFunction.OtherFunction` flags (PTZ
  direction/tour/idle-state/resume flags) or a valid `Uart.PTZPreset` array
  suggest motor/preset support.
- For recorders, PTZ requests are accepted for any channel and the device does
  not reliably report which cameras actually have motors. The UI/user must
  decide per channel.

### Encrypted/DH session variant

Some newer firmware/app sessions use an additional handshake:

- App sends `CMD_1413` (`OPMonitor Claim`, sometimes with
  `DHParameter.RandomStrA`) and receives `CMD_1414`.
- Reply variants observed:
  - **new protocol**: JSON containing an RSA public key (1024-bit,
    `EncryptAlgo: RSA_V1.5`, `DataEncryptionType`, `LoginEncryptionType`,
    `NotEncryptMsgID` including 1000/1001);
  - **old protocol**: a fixed ~150-byte binary/base64 blob.
- The app then creates a sub-session with an encrypted `CMD_1000` payload;
  subsequent commands appear encrypted. The observed login reply still
  contained `DataUseAES=false`.
- Attempts in the reference investigation to send RSA-encrypted login JSON
  returned `Ret=205`; replaying captured encrypted logins failed.
- On such firmware, plaintext `CMD_1400` can return `Ret=100` without moving
  the camera physically. Plaintext sessions may still work for video/events
  on many devices.
- Unsolved hypotheses include encrypting an AES `CommunicateKey` with the RSA
  public key inside a plaintext `CMD_1000`, a custom/RC4-like cipher for the
  old blob, or PTZ requiring an active media session.
- Do not brute-force keys, replay credentials, or bypass authentication; any
  future support should be based on legal captures and documented observed
  behavior only.

## Alarms and events

- Subscribe by sending message **1500**:

  ```json
  {"Name":"","SessionID":"0x0000002A"}
  ```

- Some devices ACK with message 1501 (`Ret`); others push events without an
  ACK or remain silent on subscription. An explicit refusal code may indicate
  events are unsupported.
- Events arrive asynchronously on message **1504**, typically:

  ```json
  {
    "Name": "AlarmInfo",
    "AlarmInfo": {
      "Channel": 2,
      "Event": "VideoMotion",
      "Status": "Start",
      "StartTime": "2026-01-01 00:00:00"
    }
  }
  ```

  The outer `Name` field may vary; clients should read the object under
  `Name` (defaulting to `AlarmInfo`).

Field observations:

- `Event`: event code; must be a non-empty string. Sanitize control
  characters/truncate for display. Unknown codes should be preserved.
- `Status` or `State`: usually `"Start"` or `"Stop"`. Missing status is
  handled differently by different clients (some default to active, some to
  stop); treat missing status cautiously.
- `Channel`: integer channel index, usually 0-based; missing/invalid values
  are sometimes treated as device-level or channel 0 depending on client.
- Common event codes:
  - `MotionDetect`, `VideoMotion`, `Motion`
  - `VideoLost`, `VideoLoss`
  - `HideAlarm`, `BlindDetect`
  - `AlarmLocal`, `IOAlarm`
  - `CrossLineDetection`, `PEAAlarm`
  - face/human/AI variants such as `FaceDetect`,
    `appEventHumanDetectAlarm`
- Alias normalization used in the field:
  - `VideoMotion` -> `MotionDetect`
  - `Motion` -> `MotionDetect`
  - `appEventHumanDetectAlarm` -> `MotionDetect` in one integration (AI
    human detection)
  - `FaceDetect` -> `MotionDetect` or face/person depending on product logic
  - `BlindDetect` -> `HideAlarm`
- Motion/CrossLine/PEA events are often debounced by clients because the
  device can emit start/stop bursts.
- Idle event connections need a read timeout (around 60 s in references) and
  reconnect logic; some devices send keepalive/ACK traffic only.
- Dropping the connection ends the subscription on most firmware.

## LAN discovery

- UDP port: **34569**.
- Request: normal DVRIP header with session 0, sequence 0, message ID `1530`,
  empty body.
- Device replies with message ID `1531` as a **broadcast to port 34569**, not
  necessarily unicast to the sender. The listening socket must bind
  `0.0.0.0:34569` with `SO_REUSEADDR` (and `SO_REUSEPORT` on systems that
  require it), enable broadcast, and send from that same socket.
- Broadcast destinations:
  - `255.255.255.255:34569`
  - plus each non-loopback IPv4 interface's subnet-directed broadcast address
    (needed on multi-homed/VPN hosts where the global broadcast uses only the
    default route).
- Repeat requests (e.g. every second for a few seconds) because UDP can drop
  packets and devices can be slow to answer.
- Response body is JSON. Extract `NetWork.NetCommon`:
  - `HostName`: string, may be empty; trim/sanitize;
  - `TCPPort`: control port (default 34567 if missing/0);
  - device IP is the UDP source address.
- Discovery is unauthenticated; anyone on the local link can answer. Cap
  stored results/deduplicate by `(ip, port)` and ignore malformed/oversized
  replies.
- Broadcast/multicast does not cross routers/VLANs; firewalls must allow
  inbound UDP 34569 replies.

## Firmware variants and pitfalls

1. **Key names with trailing spaces** in login/other replies (e.g.
   `"DeviceType "`).
2. **Different support matrix**: `SystemInfo`, `SystemFunction`,
   `Uart.PTZPreset`, config blocks, events and snapshot paths vary by
   firmware/model.
3. **Unknown config names can drop connections**; probe sparingly and open a
   fresh connection if needed.
4. **PTZ success does not mean execution**: `Ret=100` can hide no-motor
   channels, unsupported commands, or encrypted-session requirements.
5. **Recorders accept PTZ for any channel** and do not report per-channel
   motor capability reliably.
6. **Empty channel slots**: `ChannelNum` on HVR/NVR often includes slots with
   no camera; per-channel snapshot/media probes reveal real channels.
7. **Frame fragmentation/resync**: media frames cross message 1412
   boundaries; keep tail bytes on resync and cap frame/body sizes.
8. **Audio sample-rate table** is non-linear and 1-based; malformed indices
   default to 8000 Hz.
9. **Discovery replies are broadcasts**, not direct replies; binding an
   ephemeral port misses them.
10. **Channel numbering inconsistencies**: native control/PTZ/media are
    0-based; RTSP and `/webcapture.jpg` are 1-based; legacy snapshot paths are
    0-based.
11. **Snapshot placeholders**: tiny valid JPEGs (e.g. 36×25 icons) can be
    returned by legacy paths; validate dimensions.
12. **H.265/HEVC**: some devices only output H.265 even on substreams; client
    compatibility/transcoding concerns are client-side, not protocol
    capabilities.
13. **Encrypted session variant**: newer firmware may require a
    DH/RSA/encrypted handshake for some commands (notably PTZ in the app);
    plaintext behavior can differ from app behavior.
14. **Config query IDs are block-specific**: runtime blocks via 1020, config
    via 1042/1040; mismatches return errors such as `Ret=607`.
15. **Large config blocks time out**; address per-channel subsections.
16. **Event metadata varies**: missing status, varying names/aliases, outer
    `Name` key differences, optional subscribe ACK, and firmware-specific
    event codes.
17. **RTSP/HTTP snapshot numbering/auth quirks**: password may be plaintext or
    `sofia_hash` in RTSP query; wrong/empty returns 401; snapshot paths differ
    in channel base and auth.
18. **Intelbras OEM variants**: some older Intelbras IP cameras use
    NetSurveillance/Xiongmai firmware (port 34567, `.sdp` RTSP paths). Newer
    Intelbras lines may use other platforms; identify by port/UI/behavior, not
    brand alone.

## Security notes

- Native DVRIP traffic is plaintext TCP by default; the Sofia password hash is
  obfuscation, not encryption.
- RTSP/HTTP snapshot URLs may carry credentials/hashes in query strings; logs,
  screenshots, packet captures and documentation must redact them.
- Discovery trusts unauthenticated UDP replies; a malicious host on the LAN
  can advertise fake devices.
- Many Xiongmai devices ship with `admin` and an empty password (or other weak
  defaults), and cloud/P2P services enabled by default. Keep devices on a
  trusted LAN/VLAN/VPN, change defaults, and disable cloud/P2P if it is not
  needed.
- Encrypted-session research should not include brute-forcing, credential
  replay, or bypassing authentication; use only legal captures from owned
  devices and never publish device-specific secrets (passwords, serials,
  keys, captures).

## Field validation tips

- Check open ports: TCP 34567 (control/media), TCP 554 (RTSP), UDP 34569
  (discovery), common HTTP ports for snapshots.
- Verify login/keepalive with packet captures or a client; confirm whether
  login responses contain trailing-space keys.
- Probe read-only blocks with fresh connections: `SystemInfo`,
  `ChannelTitle`, `SystemFunction`, `Uart.PTZPreset`, `StorageInfo`,
  `WorkState`.
- Verify channel base and validity with both native media and RTSP:
  - native `Channel` 0-based;
  - RTSP URL `channel` 1-based (`stream=0.sdp` main, `stream=1.sdp` sub).
- Test RTSP:
  ```
  ffprobe -rtsp_transport tcp \
    "rtsp://<host>:554/user=<user>&password=<secret>&channel=1&stream=0.sdp"
  ```
  Record SDP codec (`h264`/`hevc`), audio codec (`pcm_alaw`), resolution and
  whether both main/sub are H.265.
- Test snapshots with valid JPEG dimension checks and both 1-based
  (`/webcapture.jpg`) and 0-based legacy paths.
- Test events over a persistent connection with a long read timeout; record
  raw outer `Name`, event code, channel, status/state, and whether subscribe
  was ACKed.
- Test PTZ with a visible camera and capture replies; confirm physical
  movement, diagonal command spelling, zoom command spelling, presets, and
  whether plaintext commands actually execute on that firmware.
- Compare behavior when a new session is opened immediately after login vs.
  after a media stream is active; note whether encrypted handshake
  (`1413`/`1414`) appears.

## References

- OpenIPC/python-dvr — DVRIP/Sofia library and links to older Xiongmai DVR
  API documents (Russian/Chinese):
  https://github.com/OpenIPC/python-dvr
- equake/hass-xmeye — field-tested XMEye/Sofia integration notes:
  - client/protocol: https://github.com/equake/hass-xmeye/blob/main/custom_components/xmeye/client.py
  - constants/IDs/event names: https://github.com/equake/hass-xmeye/blob/main/custom_components/xmeye/const.py
  - RTSP/snapshot/PTZ probing: https://github.com/equake/hass-xmeye/blob/main/custom_components/xmeye/camera.py
  - runtime/detection/event handling: https://github.com/equake/hass-xmeye/blob/main/custom_components/xmeye/coordinator.py
  - PTZ/encryption investigation history: https://github.com/equake/hass-xmeye/blob/main/docs/PTZ_INVESTIGATION.md
  - RTSP/codec investigation history: https://github.com/equake/hass-xmeye/blob/main/docs/STREAM_INVESTIGATION.md
- Moxnatiy/hass-xmeye protocol notes:
  https://github.com/Moxnatiy/hass-xmeye/blob/main/docs/protocol.md
- TheJenos/xmeye-control:
  https://github.com/TheJenos/xmeye-control
- RTSP/NetIP bridge with protocol notes:
  https://github.com/fabioass1s/rtsp-to-netip

Reference investigations may contain lab-specific hosts, serials, passwords
or captured payloads; never copy those values into documentation, tests or
issues.
