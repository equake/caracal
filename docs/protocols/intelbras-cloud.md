# Intelbras Cloud by serial number

Status: implemented in `crates/ibcloud`, used by `crates/driver-dahua`, with
tests against a cloud and the Dahua simulator on the same machine. **Not yet
validated on real hardware here.** Learned from
[homebridge-intelbras-cloud](https://github.com/italofialho/homebridge-intelbras-cloud)
(Apache-2.0), which validated it on an MHDX 3108 (firmware 4.000.00IB002.17,
build 2021-10-18), and from
[lleonardos/intelbras_p2p](https://github.com/lleonardos/intelbras_p2p), tested
on MHDX 1116 and 3116-C.

## What it gives

A device reached by its serial number only, with **no account and no key of the
maker's app**. The device's own user and password are asked for afterwards by
RTSP and HTTP CGI, as on the local network. Through the tunnel any TCP port of
the device can be reached: 80 for the HTTP CGI, 554 for RTSP, 5000/37777 for
RPC2, so the whole Dahua/Intelbras driver works through it.

The way always goes through the servers of Intelbras: slower than the local
network, and the servers can see the traffic, which goes unencrypted beyond
what HTTP Digest and RTSP give. The device must have Intelbras Cloud enabled
and its status `Conectado`.

## T2U CONNECT

1. **Ask for the device.** One UDP datagram to `intelbrasp2p.com.br:1250`:
   a 20-byte head followed by the serial number, zero padded to whole 8-byte
   blocks and encrypted with TEA (32 rounds, little-endian words) using the
   first 16 bytes of the head as the key.

   | At | Size | Value |
   |---:|---:|---|
   | 0 | 2 | `0x2012`, little endian |
   | 2 | 2 | `0x044D` |
   | 4 | 4 | seconds since 1970 |
   | 8 | 4 | milliseconds, as microseconds |
   | 12 | 4 | zero |
   | 16 | 2 | length of the serial with its terminator |
   | 18 | 2 | padded length |
   | 20 | | the sealed serial |

2. **The answer** has type `0x044E`, the same head layout, and a sealed body
   `serial|status|ip|port`. Only answers from the addresses of the domain are
   believed. `status` is `1` when the device can be met, with an IPv4 address
   and a port on the servers; any other status means there is no way to it
   this way (reported as `NoWayThrough`). A serial number the cloud does not
   know, or that is not connected, gets **no answer at all**, which cannot be
   told apart from the cloud being down.

3. **Meet it.** TCP to that `ip:port`, then a request like HTTP:

   ```
   CONNECT 127.0.0.1:<port> HTTP/1.1
   Host: 127.0.0.1:<port>
   T2uClient: 121
   Content-Length: 0
   ```

   An answer `HTTP/1.x 200` means the connection now carries the device's own
   port. Whatever came after the empty line is already the device's. Any other
   answer, a closed connection or no answer is `NoWayThrough`.

The device is asked for again when the place it was met stops working; the
answer is kept for 60 seconds.

## Other routes and what was found before

- **Guardian's own path** (documented in the first analysis of the app) uses
  the VVEye `T2u` library: `T2u.Init(host, 1250, key)` and `T2u.AddPortV3` open a
  tunnel whose local port speaks the private NetSDK protocol on port 37777 of
  the recorder. It needs the key and the P2P password embedded in the app and a
  NetSDK client, and is **not** used here: the CONNECT route above reaches the
  documented HTTP CGI and RTSP instead, with none of that.
- The same VDT transport and NetSDK path can be reached with
  [SIMNeo](https://github.com/malfacine/SIMNeo) (AGPL, Linux native
  reimplementation; protocol facts only were read from its notes) and with the
  vendor `libt2u` library, for example in
  [allixx/vveye-p2p-client](https://github.com/allixx/vveye-p2p-client). Both
  are alternatives, not used by Caracal.
- **No account login** is involved in reaching the video. The Intelbras account
  only serves the Guardian app's catalog, sharing and cloud recording.
- **Dahua-branded devices** use the Easy4IP cloud instead: see
  [its notes](easy4ip.md). Both are asked at once by the driver, as which one a
  device uses cannot be known before reaching it.

## Limits and caveats

- Only the CONNECT route: a device whose answer has no place to be met is
  reported as unreachable, even if its VDT path would work.
- Always through the relay of the maker: expect less bandwidth than on the local
  network, and prefer the smaller stream.
- Validated on one model (MHDX 3108) and two more (MHDX 1116 and 3116-C through
  the vendor library), not on NVDs.
- The maker's servers and the protocol may change at any time. The service is
  unofficial: the app's terms and licenses were not reviewed here.
- No hardware of this project was used in the validation.
