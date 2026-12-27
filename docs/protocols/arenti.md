# Arenti / Laxihub (ONVIF + RTSP)

Access to the mains-powered cameras of Arenti and Laxihub, which are made by
Meari: `crates/onvif` (protocol), `crates/driver-arenti` (driver) and
`tools/arenti-sim` (fake camera), over the RTSP client in `crates/rtsp`. Away from the local
network they are reached by the [Meari cloud](meari-cloud.md).

**Local access was not validated on real hardware by this project yet.** What follows comes from
manuals and from logs of others, listed under References.

## What is known

| Item | Value | From |
|---|---|---|
| Turning it on | Arenti app: *Advanced Features > Onvif settings*, with a password of its own | manual |
| ONVIF | TCP 8000 | manual |
| RTSP | TCP 8554 | manual |
| User | `admin`, with the ONVIF password, not that of the account | manual |
| Stream | `/Streaming/Channels/101` | manual |
| Media | H.264 and G.711 mu-law at 8 kHz, interleaved in TCP | log of a rooted M3-TY |
| RTSP login | HTTP Digest, realm `admin`, no `qop` | same log |
| Header names | `Cseq` is refused with 400: it has to be `CSeq` | same log |

Battery cameras and doorbells have no ONVIF. Models ending in `-TY` are for Tuya: an
M4-TY was reported to have RTSP, and an M1-TY not to.

## What the driver does

1. Asks ONVIF for the time, with no login, on the port given, or on 8000 and then 80.
   Logins carry the time of the camera, as those with another are refused.
2. Asks for the profiles. The largest picture is the main stream and the smallest the
   sub stream. If there is only one, it serves for both.
3. Takes only the port and path from the addresses the camera gives. The host is always
   the one saved, so the password never goes to another.
4. Without ONVIF, tries the stream in the manual on port 8554. **Never after a refused
   password**, which could lock the camera.

Nothing of this goes out to the internet.

## With an account too

`crates/driver-arenti/src/ways.rs` joins both ways, for one camera:

- The address comes first. While it answers, **live video never uses the cloud**. A test counts
  the times it is asked.
- Events come by the account, also at home: it is not known whether ONVIF has them.
- Recordings need an introduction by the account. At home their video is only taken straight from
  the camera, in the local network, and otherwise it is an error.
- A refused ONVIF password is an error. It does not lead to the cloud.
- With no answer in 3 s, the camera is taken from the account by its name. Its streams then try
  the address every 20 s. When it brings a keyframe, the same stream goes on from there and the
  cloud is left.
- That try first opens a connection and sends nothing. The login goes only to something that
  answers. If that is not the camera, the next try is 5 minutes later, and none follows a refused
  login: away from home, another device may have the same address.
- The two passwords are apart in the vault: that of ONVIF under the id of the device, and that of
  the account under the id followed by `-account`.

## Not known yet

`cargo run -p nvr-onvif --example probe` tells most of it for a camera. It changes
nothing in the camera and prints neither the password nor the serial number.

- **Sub stream.** No source has its path.
- **PTZ.** One project found that the camera denies having PTZ, and does not answer
  `GetStatus`, but may still obey `ContinuousMove`. The driver offers none until that
  is seen in a camera.
- **Discovery.** `crates/onvif` can search, but the driver does not use it: cameras of
  other makers answer the same way, and it is not known what tells these apart.
- **Events, recordings in the card and settings** over ONVIF.

## References

- [Arenti DOME1 manual](https://cdn-reichelt.de/documents/datenblatt/E910/ARENTI_DOME1_N_MAN-EN.pdf)
- [go2rtc issue 7](https://github.com/AlexxIT/go2rtc/issues/7): RTSP log of a Laxihub M3-TY
- [Omega-Atelier](https://github.com/Nicozrm/Omega-Atelier): PTZ of an Arenti over ONVIF
- [Laxihub M1-TY and M4-TY](https://forum.arturhome.pl/t/kamera-arenti-laxihub-m1-ty-rtsp/8311)
