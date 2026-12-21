# Dahua Easy4IP cloud by serial number

Status: implemented in `crates/dhcloud`, used by `crates/driver-dahua` for
Dahua-branded devices. Tested against a cloud and the Dahua simulator on the
same machine, with lost datagrams; **not yet validated on real hardware**.

This notes describe what the protocol does and where the limits of the
implementation are. Nothing here is official: it was learned from
[dahua-p2p-bridge](https://github.com/ducdt1298/dahua-p2p-bridge) (MIT), which
built on [dh-p2p](https://github.com/khoanguyen-3fc/dh-p2p) (MIT).

## What it gives

A device reached by its serial number only. No account is needed: the client
presents the identity of the maker's apps, which every app carries and which is
published in those two projects. The device's own user and password are asked
for afterwards by RTSP and HTTP CGI, as on the local network. Through the tunnel
any TCP port of the device can be reached: 80 for the HTTP CGI, 554 for RTSP,
5000/37777 for RPC2.

The way always goes through a relay agent of the maker: slower than the local
network, and the maker's servers can see the traffic, which goes unencrypted
beyond what HTTP Digest and RTSP give.

## Signalling (UDP, text)

Requests look like HTTP but travel over UDP. The method is `DHGET` or `DHPOST`,
and each request carries a digest of the client identity:

```
DHGET /online/p2psrv/{SN} HTTP/1.1
CSeq: 2
Authorization: WSSE profile="UsernameToken"
X-WSSE: UsernameToken Username="<client id>", PasswordDigest="<base64(sha1(nonce + created + "DHP2P:" + id + ":" + key))>", Nonce="<u32>", Created="<YYYY-MM-DDTHH:MM:SSZ>"
```

- The main server is `www.easy4ipcloud.com:8800`.
- **The CSeq is one counter shared by every socket of a handshake.** The device
  ignores `relay-channel` when its CSeq equals an earlier request's; the
  connection then never comes up and nothing reports it.
- Answers may come first as `100 Trying` and then final. Replies are read by the
  source address, for the answer to a request is not always sent by the server
  addressed.
- A `403` to `p2p-channel` means the device has a cloud password set, which is
  not implemented; it is reported as such.

### Relay handshake

| # | Socket | To | Request | Answer used |
|---|---|---|---|---|
| 1 | A | main | `/probe/p2psrv` | — |
| 2 | A | main | `/online/p2psrv/{SN}` | `<US>` = p2p server, or a refusal for an unknown device |
| 3 | A | main | `/online/relay` | `<Address>` = relay server |
| 4 | B | p2p server | `/probe/device/{SN}` | 200 = device online |
| 5 | A | main | `DHPOST /device/{SN}/p2p-channel` | read at step 8 |
| 6 | B | relay | `/relay/agent` | `<Token>`, `<Agent>` |
| 7 | B | agent | `DHPOST /relay/start/{Token}` | 200 |
| 8 | A | (main) | — | `100`, then `200`; a `403` means a cloud password |
| 9 | B | main | `DHPOST /device/{SN}/relay-channel` | 200, from the agent or main |
| 10 | B | agent | PTCP Sync | PTCP Sync, session up |

The direct (hole-punched) mode is not implemented: only the relay answer is
used.

## PTCP (UDP, binary)

Every datagram has a 24-byte head, big endian, then a body:

```
"PTCP" | seq u32 | ack u32 | pid u32 | lmid u32 | rmid u32 | body…
```

- `seq` is the byte offset of the body in the sender's stream; the 4 bytes of
  the Sync count.
- `ack` is the next byte expected from the other end (cumulative).
- `pid` is `0x0002FFFF` on a Sync; otherwise it tells the room left.
- `lmid` is the sender's own and changes with each datagram; `rmid` echoes the
  peer's last one.
- An empty body is only an acknowledgement, and takes no place in the stream.

| First byte | Body | Layout |
|---|---|---|
| `00` | Sync | `00 03 01 00` |
| `10` | Data of one connection | `0x1000_0000 \| len` u32, realm u32, `0` u32, data |
| `11` | Open a connection to a port | `11 000000`, realm u32, `0` u32, port u32, `7f000001` |
| `12` | State of a connection | `12 000000`, realm u32, `0` u32, `CONN` or `DISC` |
| `13` | Heartbeat | `13` and 11 zero bytes |

A **realm** is a random number the client picks for each connection, so one
session carries many. The device answers a Bind with `CONN`, either side closes
with `DISC`, and the other confirms it.

What matters for a long stream:

- The device only retransmits while the client acknowledges contiguous data
  alone. Advancing `ack` past a hole stops the stream within seconds of a lost
  datagram. Out-of-order data is kept and only the contiguous prefix is
  acknowledged.
- The device acknowledges heartbeats about one second late, so sending the
  oldest unconfirmed piece again before 1.5 s gives spurious retransmissions.
- The device sends payloads of at most 1280 bytes. Pieces here are 1200 bytes.
- Through the relay, about 0.7 % of datagrams arrived out of order in the
  reference's tests; all were recovered with the out-of-order buffer.

### One stream for all the connections

There is no flow control for each realm: holding the device back holds the whole
session. So:

- Each recording played or downloaded has a session of its own, with its own
  handshake, and the rest share one. If that session cannot be opened, the
  shared one is used.
- A connection alone in its session holds the device back when 8 MiB wait to be
  read: `pid` tells the room left, down to 0, and what comes regardless is not
  acknowledged until there is room.
- Where there are others, the connection that far behind is closed with an
  error, so that they go on.

That devices mind `pid`, and how long they wait with no room, was only seen in
the simulated cloud. If one hangs up, playback asks again from where it was.

## What is not covered

- Direct (hole-punched) mode.
- The device cloud password (`403`), reported as `Password`.
- The `Info` blob of `/info/device/{SN}`, needed only for that password.
- Amcrest and other OEM clouds, which have their own servers.
- Timestamps and DST of playback: RTSP playback still needs what
  [the Dahua/Intelbras notes](dahua-intelbras.md) say, through the tunnel or not.
- Real-hardware validation of any of it.
