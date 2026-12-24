# Dahua family / Intelbras recorders

Status: research notes and implementation brief. Implemented in `crates/dahua`,
`crates/driver-dahua` and `tools/dahua-sim` (HTTP CGI + Digest/Basic, RTSP
H.264/H.265 + G.711, HTTP -> HTTPS redirects with self-signed certificates,
multipart events including chunked responses, DHIP discovery, PTZ and partial
RPC2 fallback). The driver currently exposes
discovery, channels, live video/audio, PTZ/presets, events and recording
playback/download on the LAN; details/settings remain unimplemented. Dahua
playback requires absolute keyframe timestamps and a known fixed device offset
with DST disabled. Real-device validation is still pending; the legacy binary
protocol on TCP 37777 is not implemented, and
`eventManager.cgi` with `codes=[All]` may surface internal device events that
need filtering once a real recorder can be tested.

This document covers DVRs and NVRs sold by Intelbras that are built on the
Dahua platform (MHDX, iMHDX, NVD, iNVD), including their OEM variants. The goal
is a single Dahua-family integration with a small compatibility layer for
Intelbras and other OEM quirks, using:

1. the HTTP CGI API for control and metadata;
2. RTSP for live media;
3. the private binary protocol on TCP 37777 (and, where available, the framed
   JSON/RPC2 protocol) as a partial fallback.

Each transport is optional behind the same capability model. A device that
only offers a subset of the features must still be usable; unsupported features
are reported through `nvr-device` as `None` or `Error::Unsupported`.

## Through the maker's cloud

The driver reaches a device by its serial number through the maker's cloud, when
the local network does not answer or no address is given. An Intelbras
recorder uses **Intelbras Cloud** (T2U CONNECT) and a Dahua one **Easy4IP**;
both are asked at once, and one that opens the configured HTTP port is
preferred to one that only finds the device, which may answer on other ports.
The local network counts as answering when a TCP connection is accepted or
refused within 3 s; everything there is then tried, RPC2 included, before the
cloud. A refused login never goes on to the cloud. Through either tunnel the same HTTP CGI and RTSP are
spoken to the device's ports, with the device's own user and password. No
account is needed. See [Intelbras Cloud](intelbras-cloud.md) and
[Easy4IP](easy4ip.md) for the protocols and their limits. Neither has been
validated on real hardware by this project yet.

## Background

- Intelbras is not a single firmware family. Current recorder lines
  (MHDX/iMHDX/NVD/iNVD) are Dahua OEM/hardware and use the protocol Intelbras
  markets as **Intelbras-1**, which is a rebranded/adapted Dahua private
  protocol.
- Some Intelbras IP cameras (especially older/entry-level models) are
  Xiongmai/NetSurveillance (XMEye/Sofia) instead. That is a different family
  (TCP 34567, UDP 34569, RTSP `.sdp`) and belongs to the existing `dvrip`
  driver, not this one.
- The official Intelbras HTTP API manual is the Dahua HTTP API manual with
  Intelbras branding. It keeps Dahua-specific strings (`Dahua001`,
  `www.dahuatech.com`, `Dahua DDNS`, protocol types `Dahua2`/`Dahua3`) and
  shares the same revision history as the public Dahua manuals.
- Compatibility varies with model and firmware. There are reports of an
  NVD 1316 firmware without the HTTP API while iNVD models worked, and of RTSP
  404 responses for channels on some recent firmware. Always probe features
  instead of assuming a model list.

## References

### Official Intelbras

| Document | Link | Notes |
|---|---|---|
| HTTP API V3.59_Intelbras (2024-07-22) | https://botminio.apps.intelbras.com.br/dvr/HTTP_API_V3_59_Intelbras.pdf | Newest public manual for the family |
| HTTP API V3.35_Intelbras (2023-07-21) | https://botminio.apps.intelbras.com.br/sdk-api/HTTP%20API%20V3.35_Intelbras.pdf | Older behavior, useful for legacy firmware |
| SDK/API downloads | https://botminio.apps.intelbras.com.br/sdk-api/ | Vendor SDK/API files |
| Portal de Integracao | https://portal-integracao.intelbras.com.br/cameras-and-gravadores/integracao-api-cftvip-e-mibo/introducao-a-api-geral | Endpoint overview, Digest, status codes |
| NVR manuals | https://backend.intelbras.com/sites/default/files/2025-07/Manual_NVRs_02-25_site_0.pdf | Ports, RTSP, Intelbras-1 |
| MHDX manual | https://backend.intelbras.com/sites/default/files/2026-07/Manual_MHDX_1304_1308_1316_1332_01-26_site_0.pdf | Ports and RTSP URL |

### Official Dahua, mirrors, and community references

| Document | Link | Confidence |
|---|---|---|
| Dahua HTTP API V3.39 (2024-01-24) | https://rematarlazzihelp.zendesk.com/hc/article_attachments/40012181362450 | Official Dahua document, mirror |
| Dahua HTTP API V3.26 (2023-02-28) | https://wvthoog.nl/downloads/DAHUA_HTTP_API_3.26.pdf | Official Dahua document, mirror |
| Dahua HTTP API V2.76 (2019) | https://www.dahuasecurity.cam/dahua-files/download/dahua-http-api-v276 | Older subset, useful for legacy detection |
| Dahua IPC HTTP API V1.00x | https://www.dahuasecurity.cam/dahua-files/download/dahua-ipc-http-api-v100x | Legacy IP cameras |
| Dahua HTTP API for IPCSD V1.40 | https://www.dahuasecurity.cam/dahua-files/download/dahua-http-api-ipcsd-v140 | Legacy IP cameras |
| Dahua firewall/protocol guide (FR) | https://france.dahuatech.com/upload/202310/16/202310160506391691.pdf | Lists discovery multicast `239.255.255.231:37810` |
| Dahua partner integration portal | https://depp.dahuasecurity.com/register?checkTab=Integration_Protocol | Newer manuals require partner login |
| Dahua private protocol thesis (port 37777) | https://opus.hs-offenburg.de/frontdoor/index/index/docId/4233 | Academic analysis of the binary protocol |
| DahuaConsole | https://github.com/mcw0/DahuaConsole | Community implementation of DHIP/DVRIP, login modes, services |
| python-dhip | https://github.com/OpenIPC/python-dhip | Community implementation of framed JSON/RPC2 (DHIP) and discovery |
| PyIntelbras | https://github.com/wiltonsr/PyIntelbras | Wrapper for Intelbras API V3.59, tested on iNVD 9116 |
| rigelcam | https://github.com/eduardoghi/rigelcam | Rust/Qt client tested on NVD 1308 and NVD 7132; notes RTSP quirks |
| cleo-dev/cameras-intelbras | https://github.com/cleo-dev/cameras-intelbras | Rust HTTP Digest/table parser and RTSP URL helpers |

The Intelbras HTTP API V3.59 is newer than the public Dahua V3.39 manual.
The latest Dahua manuals are distributed behind the Dahua partner portal.

## Transport priority

Recommended order for connecting and opening features:

1. **HTTP CGI + Digest** on the configured HTTP port (default 80).
2. **RTSP** on the port read from `RTSP.Port` (default 554), using the same
   credentials.
   Media comes interleaved on the RTSP connection; a device that refuses that
   transport gets RTP over UDP instead (on the LAN only: tunnels carry TCP alone).
   The client is the shared `crates/rtsp`.
3. If HTTP fails at the transport/protocol level (not an authentication
   failure), try the **binary fallback**:
   - framed JSON/RPC2 (DHIP) on the configured/known ports;
   - legacy Dahua private binary protocol on TCP 37777.

Never downgrade to another transport after an authentication rejection.
Repeated bad logins can lock the account on real devices.

## Device profile and quirks

Use capability probing plus a profile inferred from responses. Do not encode
behavior solely by brand string.

Suggested profile fields:

- `vendor`: Dahua, Intelbras, unknown OEM.
- `api_version`: `IntervideoManager.cgi?action=getVersion&Name=CGI`, or
  inferred from which endpoints work.
- `http_port`: user-configured port, default 80.
- `rtsp_port`: from `RTSP.Port`, default 554.
- `zoom_swapped`: see PTZ notes.
- `supports_modern_json`: `/cgi-bin/api/...` endpoints available.
- `supports_rpc2` / `supports_legacy_binary`: discovered during fallback.
- `rtsp_path_template`: default `/cam/realmonitor`, overridable for OEMs.

Hints that a device is an Intelbras variant:

- `magicBox.cgi?action=getDeviceType` returns `MHDX ...`, `NVD ...`, or `DVR`.
- `getSoftwareVersion` contains strings such as `IB000` (for example
  `4.001.00IB000`).
- Discovery reports `Vendor`/`Manufacturer` as `Intelbras`, `Dahua`, or
  `Private`; treat all as valid.

None of these are reliable capability indicators by themselves. Firmware and
model differences matter more.

## HTTP CGI API

### Authentication

- Primary scheme: **HTTP Digest**, RFC 7616.
- First request without credentials returns `401` with:

  ```http
  WWW-Authenticate: Digest realm="Login to ...", qop="auth", nonce="...", opaque="..."
  ```

- Re-send with `Authorization: Digest ...`.
  - Compute `HA1 = md5(user:realm:password)`.
  - `HA2 = md5(method:uri)`.
  - With `qop=auth`:
    `response = md5(HA1:nonce:nc:cnonce:qop:HA2)`.
  - Without `qop`, use `md5(HA1:nonce:HA2)`.
  - Send `username`, `realm`, `nonce`, `uri`, `response`, `opaque` (if
    present), `qop`, `nc`, `cnonce`, and `algorithm` if advertised.
- Wrong digest normally returns `403`. An expired/stale nonce returns `401`;
  parse the new challenge and retry once.
- Some portal pages mention **Basic** as well. Support Basic as fallback, but
  try Digest first.
- Cache a challenge per connection/client when possible to reduce round trips;
  always be ready for a fresh `401` challenge.
- Digest authenticates but does not encrypt traffic. Use only on trusted
  LAN/VPN, or HTTPS where the device supports it reliably.

### Conventions

- Endpoints are case-sensitive (`configManager.cgi`, not
  `configmanager.cgi`).
- Base URL: `http://<host>:<http_port>/cgi-bin/<file>.cgi?action=...`.
- `GET` with query parameters for legacy CGI.
- Responses are usually `text/plain` `key=value` lines; config responses use
  `table.<Name>[<index>].<Field>=<value>`.
- Errors may be plain text or JSON:
  `{"ErrorCode": 10086, "ErrorMsg": "Bad Request!"}`.
- Common HTTP status codes: 200, 400, 401, 403, 404, 415, 500.
- Channel indexing:
  - request parameters such as `channel=1` are **1-based**;
  - response/config array indices (`table.ChannelTitle[0]`,
    `EventBaseInfo.Index`) are **0-based**.
  - Conversion must happen only at the protocol boundary.
- Do not call `setConfig` in the viewer driver. Many settings interrupt
  streams or reboot modules.

### Endpoints needed by the integration

#### Device identity and probe

| Purpose | Request |
|---|---|
| Auth check / displayed model | `GET /cgi-bin/magicBox.cgi?action=getDeviceType` |
| Hardware version | `GET /cgi-bin/magicBox.cgi?action=getHardwareVersion` |
| Software version | `GET /cgi-bin/magicBox.cgi?action=getSoftwareVersion` |
| Serial number | `GET /cgi-bin/magicBox.cgi?action=getSerialNo` |
| Machine name | `GET /cgi-bin/magicBox.cgi?action=getMachineName` |
| Device class (`DVR`, `NVR`, etc.) | `GET /cgi-bin/magicBox.cgi?action=getDeviceClass` |
| System info | `GET /cgi-bin/magicBox.cgi?action=getSystemInfoNew` |
| Vendor | `GET /cgi-bin/magicBox.cgi?action=getVendor` |
| API version (`Name=CGI`) | `GET /cgi-bin/IntervideoManager.cgi?action=getVersion&Name=CGI` |
| ONVIF version (`Name=Onvif`) | `GET /cgi-bin/IntervideoManager.cgi?action=getVersion&Name=Onvif` |

#### Channels

| Purpose | Request | Notes |
|---|---|---|
| Channel names and likely channel count | `GET /cgi-bin/configManager.cgi?action=getConfig&name=ChannelTitle` | `table.ChannelTitle[i].Name=...`; `|` is a line break |
| Local video inputs | `GET /cgi-bin/devVideoInput.cgi?action=getCollect` | `result=<count>` |
| Max remote channels (NVR) | `GET /cgi-bin/magicBox.cgi?action=getProductDefinition&name=MaxRemoteInputChannels` | `table.MaxRemoteInputChannels=<n>` |
| Number of substreams | `GET /cgi-bin/magicBox.cgi?action=getProductDefinition&name=MaxExtraStream` | Values 1, 2, or 3 |
| Configured NVR camera list | `GET /cgi-bin/LogicDeviceManager.cgi?action=getCameraAll` | May be absent or use `/cgi-bin/api/...` on newer firmware |
| Online state of remote channels | `POST /cgi-bin/api/LogicDeviceManager/getCameraState` | JSON body, newer firmware only |
| Subscribe to camera state | `POST /cgi-bin/api/LogicDeviceManager/attachCameraState` | Multipart stream, optional |

Channel count strategy:

1. Use `ChannelTitle` entries if present and non-empty.
2. Fall back to `MaxRemoteInputChannels`, then `devVideoInput.cgi?action=getCollect`,
   then `info.cameraNum` from `getSystemInfoNew`.
3. Only assume 1 channel if nothing else is available and the device looks like
   a single camera.
4. Avoid reporting channels with empty/disabled titles as working cameras?
   Check on real hardware: recorders often expose fixed channel slots where
   some cameras are offline. Offline channels must fail per stream without
   failing the whole device.

#### RTSP configuration

```
GET /cgi-bin/configManager.cgi?action=getConfig&name=RTSP
```

Example:

```
table.RTSP.Enable=true
table.RTSP.Port=554
table.RTSP.RTP.StartPort=20000
table.RTSP.RTP.EndPort=40000
```

Use `RTSP.Port` for the live connection; fall back to 554 if the table is
missing or unsupported.

#### PTZ

Base: `GET /cgi-bin/ptz.cgi`.

| Operation | Request |
|---|---|
| Start movement | `action=start&channel=1&code=Up&arg1=0&arg2=5&arg3=0` |
| Stop movement | `action=stop&channel=1&code=Up&arg1=0&arg2=0&arg3=0` |
| Go to preset | `action=start&code=GotoPreset&channel=1&arg1=0&arg2=<preset>&arg3=0` |
| List presets | `action=getPresets&channel=1` |
| Current protocol capabilities | `action=getCurrentProtocolCaps&channel=1` |
| Protocol list | `action=getProtocolList&channel=1` |
| Status | `action=getStatus&channel=1` |

Codes:

```
Up Down Left Right
LeftUp RightUp LeftDown RightDown
ZoomTele ZoomWide
FocusNear FocusFar
IrisLarge IrisSmall
GotoPreset SetPreset ClearPreset
```

Details:

- `channel` is 1-based; presets are numbered from 1.
- Speed is 1..8.
- Simple movement speed is in `arg2`.
- Diagonal movement uses `arg1` for vertical speed and `arg2` for horizontal
  speed according to the manuals.
- `getCurrentProtocolCaps` reports `caps.Pan`, `caps.Tile`, `caps.Zoom`,
  `caps.Focus`, `caps.PresetMax`, etc. Use it only where it is meaningful
  (single cameras). On recorders, the device usually accepts PTZ commands for
  any channel and cannot tell which cameras actually move; expose
  `moves: None` so the UI asks the user.
- **Zoom naming quirk**: both Dahua and Intelbras manuals describe
  `ZoomWide` as "Zoom in" and `ZoomTele` as "Zoom out", the reverse of the
  usual conventional names. Treat the document mapping as configurable per
  profile (`zoom_swapped`) and verify on real hardware. Keep a note in the
  UI/settings if needed.
- Presets response uses lines such as `presets[0].Index=1`,
  `presets[0].Name=...`; parse numeric indices and sort them.

#### Events and alarms

Preferred legacy endpoint (documented in Intelbras V3.59, section 4.4.3):

```
GET /cgi-bin/snapManager.cgi?action=attachFileProc&channel=-1&heartbeat=5&Flags[0]=Event&Events=All
```

Alternative newer endpoint described by the Intelbras portal:

```
GET /cgi-bin/eventManager.cgi?action=attach...
GET /cgi-bin/eventManager.cgi?action=getCaps
```

`snapManager.cgi` response is `multipart/x-mixed-replace; boundary=...` with
parts:

- `text/plain` event blocks:

  ```
  Events[0].EventBaseInfo.Code=VideoMotion
  Events[0].EventBaseInfo.Action=Start
  Events[0].EventBaseInfo.Index=0
  Events[0].Channel=0
  ```

- `image/jpeg` event snapshots (ignore for the initial event stream; do not
  feed them to the video decoder).
- `text/plain` blocks containing `Heartbeat`.

Rules:

- `Action` can be `Start`, `Stop`, or `Pulse`.
- `Index`/`Channel` are 0-based.
- Send `channel=-1` to receive events for all channels.
- `heartbeat` range is 1..60 seconds; keep the connection alive and reconnect
  on failure.
- Event codes vary by device/firmware. Known common codes include
  `VideoMotion`, `VideoLoss`, `VideoBlind`, `AlarmLocal`,
  `FaceRecognition`, `CrossLineDetection`, intrusion/IVS codes, traffic
  codes, and others.
- Map to neutral `EventKind`: motion -> `Motion`, loss -> `VideoLost`,
  blind/covered -> `Covered`, local alarm -> `Sensor`, person/face/IVS
  categories -> `Person`/`Intrusion`/`Other(name)` as appropriate. Unknown
  codes must become `Other(name)`.
- Decide how `Pulse` maps into the `nvr-core` alarm model (it is a momentary
  event, not a persistent start).

#### Snapshots and MJPEG

- JPEG snapshot: `GET /cgi-bin/snapshot.cgi?channel=1&type=0`.
- MJPEG stream: `GET /cgi-bin/mjpg/video.cgi?channel=1&subtype=0`
  (`multipart/x-mixed-replace`). Not suitable as the primary live path when
  RTSP is available.

#### Modern JSON APIs

Newer firmware exposes REST-like endpoints under `/cgi-bin/api/...`
(`LogicDeviceManager`, `MagicBox`, `faceBoard`, etc.), often with JSON bodies.
They are not present on all devices and should be treated as optional
capability probes, not required paths.

### HTTP error handling

- `401` with a challenge: retry once with credentials.
- `403`: authentication rejected (`Error::Auth`).
- `400/404` on an optional endpoint: mark feature unsupported; do not fail the
  whole device.
- `500`/unexpected JSON/plain text: protocol error with response context.
- Connection refused/timeout: try binary fallback only after distinguishing
  from an HTTP application error.

## RTSP live media

### URL and session

```
rtsp://<user>:<pass>@<host>:<rtsp_port>/cam/realmonitor?channel=<N>&subtype=<S>
```

- `channel=N` is 1-based.
- `subtype=0`: main stream; `1`: extra stream 1; `2`: extra stream 2 if
  `MaxExtraStream` allows.
- Some firmware/OEMs accept extra query parameters such as `unicast=true` or
  `proto=Onvif`; do not require them, but allow path-template overrides.
- Auth is Digest (some older firmware also allows Basic). Send `DESCRIBE`
  first, handle `401`, then retry with `Authorization`. Reuse session state
  for `SETUP`/`PLAY`; if the server issues a fresh challenge, retry those too.
- Prefer TCP interleaved transport:

  ```http
  SETUP <track-url> RTSP/1.0
  Transport: RTP/AVP/TCP;unicast;interleaved=0-1
  ```

  Then `PLAY` with `Session: <id>` and `Range: npt=0.000-`.
- Handle interleaved frames:
  `0x24`, channel byte, 16-bit big-endian length, payload.
- Ignore RTCP channels (usually odd channel numbers).
- Keep-alive via `OPTIONS`/`GET_PARAMETER` if the session is idle; set a
  reasonable read timeout so a dead connection can reconnect.
- Dropping the TCP socket ends the stream; send `TEARDOWN` if convenient.

### SDP and RTP depacketization

- Parse SDP `m=video`, `a=control`, `a=rtpmap`, and `a=fmtp`.
- Video codecs: H.264 (`H264/90000`) and H.265/HEVC (`H265/90000`).
  MJPEG is possible on some devices but not the primary path.
- H.264 parameter sets may be in `sprop-parameter-sets` (Base64) or delivered
  in-band. H.265 may use `sprop-vps`/`sprop-sps`/`sprop-pps`.
- Cache parameter sets and ensure every keyframe/output packet handed to the
  decoder has the required Annex-B parameter sets. The existing `nvr-media`
  decoder expects Annex-B H.264/H.265 access units and uses parameter sets
  for Android hardware decoder switching.
- Depacketizers required:
  - H.264: single NAL, STAP-A, FU-A (RFC 6184); ignore/handle STAP-B/MTAP
    safely.
  - H.265: single NAL, AP, FU (RFC 7798).
  - Audio: RTP payload formats 0 (PCMU) and 8 (PCMA) map directly to
    `AudioCodec::PcmMulaw` and `PcmAlaw` at 8000 Hz.
  - AAC may appear on newer devices; current `nvr-device` contract has no AAC
    variant, so skip or document as a limitation.
- Keyframe flags:
  - H.264 NAL type 5 (IDR); also handle SPS/PPS NAL types before it.
  - H.265 IRAP NAL types (BLA/IDR/CRA, roughly 16..21).
- Use RTP marker/timestamp changes to delimit access units; tolerate packet
  loss by dropping unusable partial frames and waiting for the next keyframe.
- RTSP 404 / stream unavailable: report per-channel failure; retry through
  `LiveView` backoff. Do not tear down the whole device.

### Other media endpoints

- Recording search: `mediaFileFind.cgi` with `factory.create`, `findFile`,
  `findNextFile`, `close` and `destroy` (Intelbras HTTP API V3.59 §4.10.5).
  The driver paginates until `found=0`, deduplicates and always cleans up the
  finder. `days` searches the whole month because no official monthly calendar
  mask was found.
- Playback RTSP: `/cam/playback?channel=N&starttime=YYYY_MM_DD_HH_MM_SS&endtime=...`.
  The driver also tries `Range: clock`, `Rate-Control: no` and
  `Require: onvif-replay`, with one reconnect only for option refusal. Absolute
  time comes from RTP extension `0xABAC` or an explicit clock/RTP-Info base;
  missing timing returns `Unsupported`.
- File stream: `rtsp://host:port/<absolute .dav path>`.
- HTTP API also documents binary `RPC_Loadfile`/`loadfile.cgi` and a legacy "DH"
  stream format. DHAV/DH demuxing is a separate future slice; it is not needed
  for the current RTSP playback/download path.

## LAN discovery: DHIP over UDP 37810

This is not in the public Intelbras/Dahua HTTP API PDF; the format below is
widely observed and implemented by community tools. Validate on real devices.

### Probe packet

32-byte header + JSON body. Header fields are 32-bit little-endian:

| Offset | Field | Value |
|---:|---|---|
| 0 | head size | `0x20` |
| 4 | magic | `b"DHIP"` (`0x50494844` LE) |
| 8 | sessionID | 0 |
| 12 | requestID | 0 |
| 16 | packageLength | `len(json)` |
| 20 | packageIndex | 0 |
| 24 | messageLength | `len(json)` |
| 28 | dataLength | 0 |

JSON body:

```json
{"method":"DHDiscover.search","params":{"mac":"","uni":1}}
```

### Destinations and quirks

Sources disagree on the multicast group:

- Official Dahua firewall guide: `239.255.255.231:37810`.
- Community tools: `239.255.255.251:37810`.
- Broadcast implementations also use `255.255.255.255:37810` and
  subnet-directed broadcasts for each interface.
- Older devices reportedly answer a single non-null byte (for example `0xFF`)
  sent to UDP 37810, replying with the same framed JSON format.

Implementation should send the structured probe repeatedly (about every
second) during discovery to all of:

- `239.255.255.231:37810`
- `239.255.255.251:37810`
- `255.255.255.255:37810`
- each local IPv4 interface broadcast address if available

Socket needs `SO_BROADCAST`, `SO_REUSEADDR` (and `SO_REUSEPORT` on macOS if
needed), and should tolerate one destination failing.

### Response

Response is the same 32-byte header + JSON, for example:

```json
{
  "method": "client.notifyDevInfo",
  "params": {
    "deviceInfo": {
      "DeviceType": "MHDX ...",
      "MachineName": "...",
      "SerialNo": "...",
      "DeviceClass": "NVR",
      "Vendor": "...",
      "Manufacturer": "...",
      "IPv4Address": { "IPAddress": "192.168.0.100" },
      "Port": 37777,
      "HttpPort": 80,
      "VideoInputChannels": 8,
      "RemoteVideoInputChannels": 0
    }
  }
}
```

Parsing rules:

- Ignore our own echoed probe (`DHDiscover.search`).
- Locate JSON robustly (after header, allowing null/newline padding); replies
  may vary slightly between firmware.
- Use `params.deviceInfo` if present; tolerate flat or differently nested
  variants.
- Do not filter by `Vendor`/`Manufacturer` string; accept Dahua, Private,
  Intelbras, and unknown if the packet shape is valid.
- Use the reported `IPv4Address.IPAddress` when it is a valid non-zero address,
  otherwise the UDP source address. Keep source address available for reachability.
- Use `HttpPort` as the HTTP API port for `Found.port` (omit/None when 80 so
  the UI displays just the host). Do **not** use `Port` (usually 37777, the
  private protocol port) as the HTTP port.
- Name: `MachineName`, else `DeviceType`, else serial, sanitized for control
  characters and length-limited.
- Replies are typically unicast to the sender; multicast/broadcast does not
  cross routers/VLANs.
- Firewall must allow inbound UDP replies and outbound broadcast/multicast.

## Binary fallback

The HTTP API is the primary path. The binary fallback exists for devices or
firmware where the HTTP CGI service is disabled, missing, or too limited, and
for future features not exposed via HTTP. It does not need to be complete on
day one. Model it as a capability-graded fallback.

### Two different protocol families on the Dahua side

Do not confuse them with Xiongmai DVRIP/Sofia on TCP 34567.

#### A. Framed JSON/RPC2 (DHIP), often TCP 5000

Community references sometimes also call this "DHIP". It uses the same 32-byte
little-endian header as discovery:

```
size=0x20, magic="DHIP", session, request_id,
package_length, package_index, message_length, data_length
```

Followed by JSON (and optional binary data). JSON calls look like:

```json
{"method":"global.login","id":1,"params":{...}}
```

Two-stage login:

1. Send `global.login` with `userName`, empty `password`, `clientType`,
   `loginType`; response carries `session`, `params.realm`, `params.random`,
   and an error code such as `268632079` meaning "challenge".
2. Compute:

   ```
   pwd_hash = MD5_UPPER(username + ":" + realm + ":" + password)
   response = MD5_UPPER(username + ":" + random + ":" + pwd_hash)
   ```

   Send `global.login` again with `password=response`, `realm`, `random`,
   `authorityType=Default`, `passwordType=Default`, etc. Reuse the session.
3. Keep alive with `global.keepAlive` (`{"timeout":N,"active":true}`), roughly
   every interval reported by the login response minus a safety margin.
4. Method namespaces observed/documented: `magicBox.*` (device info),
   `configManager.getConfig/setConfig`, `ptz.*`, `eventManager.attach`,
   `snapManager.*`, `system.listMethod`, etc. Support only the subset needed
   and probe availability.

Port notes: community tools report RPC2 normally on TCP 5000, sometimes also
reachable on HTTP port 80, and some devices use other ports. Probe only with
known configured ports and bounded retries. Do not enumerate aggressively.

#### B. Legacy Dahua private binary protocol on TCP 37777

The traditional "Dahua Private Protocol"/Intelbras-1 service port. Public
knowledge is incomplete and several firmware generations exist:

- Binary header/framing with login challenge: request realm/random, compute
  digest, return hash, check error codes; session ID assigned after login.
- Supports configuration, PTZ, media streaming, alarms/events, and device
  metadata, but payload formats and command IDs vary across versions.
- Some variants are plain binary; newer firmware carries JSON payloads inside
  binary frames (message type `0xF6` is observed in Dahua tools) and can
  overlap with the RPC2-style methods above.
- Authentication variants include legacy hash schemes and 3DES-related logon
  modes. Do not attempt unsafe modes or credential dumping; implement only
  normal logged-in user operations.
- Earlier SDK generations also add encryption/transport distinctions
  (`Private`, `Dahua2`, `Dahua3`, `General`, `Onvif`, etc.), which affect how
  cameras talk to an NVR, not necessarily how this app talks to a recorder.

Reference starting points:

- DahuaConsole repository (`net.py`, `dahua.py`, `dahua_logon_modes.py`) for
  protocol framing, login modes, available services, and keepalive.
- The academic thesis listed above for the header, message types, and request
  framing.
- Community Wireshark dissectors for field layouts.

Recommended fallback scope, in order (implement only what is proven/testable):

1. Login/authentication and keepalive.
2. Device identity, model, channel count/titles.
3. RTSP-independent live media only if RTSP is unavailable and the frame
   format is understood; initially RTSP remains required for live video.
4. PTZ start/stop/goto preset.
5. Events/alarms if a stable event subscription is documented/tested.

Until a fallback feature is implemented and verified, return
`Error::Unsupported` or omit the capability; never pretend success.

### Fallback state machine

```
connect(endpoint):
  try HTTP connect (getDeviceType)
    success -> detect profile and capabilities; use HTTP + RTSP
    auth error -> fail (do not try other protocols with same credentials)
    network/protocol error ->
      try RPC2 framed JSON on fallback ports (37777? / 5000 / configured)
      try legacy binary on 37777 if a login implementation exists
      if any succeeds -> mark partial capabilities; still try RTSP for media
      else return the original/combined error
```

Log which transport/capabilities were selected, but never log passwords or
session secrets.

## Mapping to `nvr-device`

No contract changes are required for the initial HTTP + RTSP path.

- `Driver::id`: stable id stored in devices.json, for example `"dahua"` or
  `"intelbras"`. If both names are offered, keep one protocol crate and make
  the driver id stable; avoid tying compatibility to a brand string.
- `Endpoint.port`: HTTP API port. RTSP port comes from device config with
  fallback 554. Binary fallback ports are driver-internal.
- `DeviceInfo.model`: `getDeviceType` (fallback: machine name/model from
  discovery).
- `Channel.id`: 0-based internal id; API channel = `id + 1`.
- `Channel.name`: `ChannelTitle` entry (replace `|` with space), else
  `CH<n>`.
- `Channel.moves`: `None` for multi-channel recorders; for a single-camera
  device, query PTZ caps and report `Some(true/false)` only if the device
  clearly supports it.
- `Channel.presets`: from `ptz.cgi?action=getPresets` when known PTZ-capable;
  sorted numeric preset indices.
- `Live`:
  - `StreamKind::Main` -> RTSP subtype 0;
  - `StreamKind::Sub` -> subtype 1;
  - one RTSP session per channel/stream (matching current `LiveView` model);
  - H.264/H.265 to `VideoPacket`, G.711 PCMA/PCMU to `AudioPacket`.
- `Ptz`: maps `Move` and `PtzAction` to `ptz.cgi`; `GoTo` maps to `arg2`;
  speed clamp 1..8.
- `Events`: `snapManager.cgi` multipart subscription; map event names/actions
  to `Event`/`EventKind`; `Unsupported` on 4xx or missing endpoint.
- Error mapping:
  - HTTP 401 after retry, invalid credentials, binary auth failure ->
    `Error::Auth`.
  - HTTP 403 is a missing permission (`Error::Forbidden`), per the Intelbras
    API status codes. A wrong password is 401. (Some older notes mention 403
    for a rejected digest; if a real device does that, the two cannot be told
    apart without another endpoint.)
  - timeout -> `Error::Timeout`.
  - 404/400/unsupported endpoint/binary service -> `Error::Unsupported` or
    protocol debug context.
  - I/O -> `Error::Io`.
  - malformed responses -> `Error::Protocol`.

## Suggested implementation layout

Adapt to the repository's current structure, but keep vendor logic out of
`core`, `media` and `ui`.

- Protocol crate (for example `crates/dahua`):
  - `http`: minimal HTTP client, Digest + Basic auth, response parser.
  - `cgi`: typed wrappers for `magicBox`, `configManager`, `devVideoInput`,
    `ptz`, `snapManager`, `snapshot`.
  - `rtsp`: RTSP session/transport, SDP parser, RTP depacketizers
    (H.264/H.265/G.711).
  - `discovery`: DHIP UDP probe/parser.
  - `binary`: RPC2 framed JSON and optional legacy 37777 fallback.
  - `profile`: vendor/quirks detection and capability set.
- Driver crate (for example `crates/driver-dahua` or existing equivalent):
  - `Driver`, `Device`, `Live`, `Ptz`, `Events` implementations.
- Simulator crate/tool (for example `tools/dahua-sim`):
  - configurable HTTP CGI + Digest, RTSP interleaved RTP, multipart events,
    DHIP discovery responder, and binary/RPC2 endpoints.
- UI: add the driver to `Platform.drivers` on desktop and Android. Ensure the
  user can choose the driver/protocol for manually entered devices when more
  than one driver exists; discovery results already carry a driver id.

## Testing without hardware

Build a fake recorder with selectable profiles:

1. **Modern Dahua profile**: HTTP API + Digest + H.265 RTSP + PCMA audio + events.
2. **Intelbras legacy profile**: custom HTTP port, Basic-auth RTSP, old API
   subset, DeviceType `MHDX ...`, firmware `...IB...`.
3. **Partial NVR profile**: some channels offline, `LogicDeviceManager`
   missing or modern JSON API returning 404, events unsupported.
4. **Discovery variants**: replies to multicast `.231`, `.251`, broadcast, or
   single-byte probe; `HttpPort` differs from `Port`.
5. **RTSP failure profile**: 404 on a channel, 401 stale nonce, TCP timeout.
6. **No HTTP profile**: only binary/RPC2 available, to verify fallback and
   partial capability reporting.
7. **Bad credentials**: verify no fallback login storm and `Error::Auth`.

Unit tests:

- Digest parameter parser (quoted values, empty opaque, qop/no-qop, stale
  nonce), Basic fallback.
- `key=value` / `table.*` parser and channel index conversion.
- SDP parser and RTP depacketizers:
  H.264 single/STAP-A/FU-A, H.265 single/AP/FU, G.711 PCMA/PCMU,
  keyframe detection, parameter-set injection.
- Multipart event parser (events, JPEG blocks, Heartbeat, split boundaries).
- DHIP probe encoding, header endianness/lengths, reply parsing, self-echo
  filtering, vendor-agnostic acceptance.
- RPC2 framing, two-stage digest login, keepalive timeout handling.
- Legacy binary login/frame parser using recorded fixtures.

Integration tests:

- Driver against simulator for connect/channel list/live/PTZ/events.
- Verify `LiveView` decodes simulated stream and audio reaches sink.
- Verify fallback triggers only on transport/protocol errors, not auth errors.

## Hardware validation checklist

When a real Intelbras/Dahua device is available:

1. Confirm reachable ports: HTTP (80/custom), RTSP 554/custom, 37777, 5000.
2. Capture raw responses for `getDeviceType`, `getHardwareVersion`,
   `getSoftwareVersion`, `getVendor`, `getSerialNo`, `getSystemInfoNew`,
   `IntervideoManager?action=getVersion&Name=CGI`.
3. Verify auth flow (Digest realm/opaque/qop, Basic availability, 403/401
   handling, lockout behavior).
4. Check which `configManager.cgi` tables exist and which are read-only.
5. Verify channel count/titles on DVR (analog + IP) and NVR (remote channels,
   offline slots).
6. Probe modern `/cgi-bin/api/...` endpoints and RPC2 on 5000/37777.
7. Validate RTSP with `ffprobe -rtsp_transport tcp`:
   SDP, codecs, audio codec/sample rate, keyframes, 401 handling, 404 behavior.
8. Test PTZ for all directions, diagonals, zoom in/out naming, focus, presets.
9. Test `snapManager.cgi` with `Events=All` and `eventManager.cgi` with
   `codes=[All]`, list actual event codes and `Action` values, and decide
   which device-internal events must be filtered out; check heartbeat behavior,
   disconnect/reconnect and chunked transfer encoding.
10. Test discovery with firewall on/off; capture which destination/module
    (`.231`, `.251`, broadcast) the device answers.
11. If implementing binary fallback, capture login and one call per feature;
    record firmware/model and compare with references.

## Security and legal notes

- HTTP Digest/RTSP Basic/Dahua protocols do not provide confidentiality.
  Keep cameras on a trusted LAN or VLAN/VPN; never expose 80/554/37777/37810
  to the internet.
- Never send repeated failed login attempts; real devices may lock accounts.
- Only implement normal authenticated client operations. Do not include
  credential-dumping or security-bypass features from research tools.
- Intelbras and Dahua are trademarks of their owners. Community references
  are not affiliated with either vendor; review their licenses before
  copying code.
- Vendor SDKs (Dahua NetSDK, Intelbras SDK) are not part of the planned
  implementation path; all transports above are network protocols without
  proprietary binaries.
