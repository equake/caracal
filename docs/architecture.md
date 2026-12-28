# Architecture

Caracal is made so that its pieces can change for others: a new brand of
recorder, another interface, or a program with no interface at all. This page
tells what the pieces are, what each must not know, and what to do to change
one.

## The pieces

```text
 apps/desktop, apps/android       start everything, and offer what is of the system
 ├── crates/ui                    the window: Slint and wgpu
 │   └── crates/playback          live video, recordings and files, with crates/media
 │       └── crates/core          saved devices, sessions, views, alarms, reconnection
 │           └── crates/device    the contract: what any recorder may do
 └── crates/drivers               the list of drivers
     ├── crates/driver-xmeye      the contract, over crates/dvrip and crates/xmcloud
     ├── crates/driver-dahua      the contract, over crates/dahua, crates/ibcloud and crates/dhcloud
     └── crates/driver-arenti     the contract, over crates/onvif, crates/rtsp and crates/meari
```

`crates/rtsp` holds the RTSP client, HTTP/RTSP authentication, RTP depacketizers
and tunnels shared by the drivers that speak RTSP. `crates/onvif` knows no brand
either: another driver may use it.

The two branches only meet in the apps. The interface gets drivers as
`Arc<dyn Driver>` and never learns which they are.

| Limit | What it allows |
|---|---|
| Protocol crates know nothing of the app, not even the contract | Each can be used, or published, by itself |
| `device` knows no driver and no user of them | Both sides change apart |
| `core` knows no protocol, no Slint and no FFmpeg | Programs with no pictures, and small |
| `playback` knows no Slint | Another interface gets decoded pictures ready |
| `ui` knows no protocol | A new brand changes nothing in it |

`scripts/check-layers.sh` fails if one of them is crossed, also through a
dependency of a dependency.

## Adding a brand

1. A crate with the protocol, with its tests. It should not depend on
   `nvr-device`.
2. A driver crate that implements `Driver` and `Device`. What the device cannot
   do stays `None`: `Device::ptz`, `events`, `recordings`, `details` and `raw`
   have that by default, and the interface hides what is not there.
3. A line in `crates/drivers/src/lib.rs`. The id is saved with the devices of
   the users, so it never changes.
4. A fake device in `tools/`, the capability table in the README and a page in
   `docs/protocols/`.

Errors matter as much as the rest: `Error::is_final` tells what insisting cannot
help. A driver that gives a wrong password as something else makes the app try
again, and the device lock the account.

Another model of a brand that is already there goes in its driver, as a
`Profile` in `crates/dahua` does. A new driver is for another protocol.

## Another interface

What is not about the window is below `crates/ui`:

| Need | Piece |
|---|---|
| Saved devices, views and choices | `core::Registry` |
| Checking what someone typed | `core::Draft`, `core::SavedView` |
| Passwords, connecting, searching and QR codes | `core::Hub` |
| A view of many devices, as if it were one | `core::SavedView::device` |
| Which channels are on screen, and which streams that takes | `core::Stage` |
| Alarms, and orders to the motor | `core::Alarms`, `core::Mover` |
| What was recorded in a day, and moving in it | `core::Day` |
| Copies of the settings | `core::Backups` |
| What the system offers, such as where to keep videos | `core::Platform` |
| Pictures of a camera, or of a recording | `playback::LiveView` |
| Recordings as files, one after the other | `playback::Downloads` |

What another toolkit would have to do again is the window itself
(`crates/ui/ui/*.slint`), drawing the pictures (`crates/ui/src/video.rs` and the
converter to RGB), the translations, and what ties them to the above:
`crates/ui/src/player.rs` and `devices.rs`. In those two there are still some
decisions that are not about drawing, such as what stops when the window is
hidden, when the sound is heard, and what follows each action of the user. See
[issue #36](https://github.com/equake/caracal/issues/36).

A front end in another language, such as Swift or Kotlin, would also need a
layer of functions and events it can call. None was made: it would be a guess
before there is one to use it.

## Without an interface

A relay, a recorder or a service of alarms needs `core` and `drivers` only.
`core::feed` follows a channel, connects again when needed and gives the packets
as the device sent them. `crates/drivers/examples/relay.rs` passes a camera on
to any number of viewers over one connection to the device, in about 90 lines.

To become a real relay it would need:

- a protocol that players know, such as RTSP, WebRTC or HLS, as another crate
  beside `playback`;
- users and encryption, as whoever gets to the port of the example sees the
  camera;
- a `Secrets` for servers, where there is no vault of a desktop;
- one `feed` for each channel and stream, started with the first viewer and
  stopped after the last one.

## Where it runs

- The interface has one thread. Nothing there may wait for a device.
- A `tokio` runtime with two threads does the network. What may block them, such
  as the vault or a disk, goes through `spawn_blocking`.
- Each picture being watched has a thread that decodes. Between it and the
  network there is a queue with a limit: if the decoder is late, pictures are
  dropped up to the next key frame.

## Where the ideas came from

- [Crux](https://github.com/redbadger/crux): the behavior of an app in a core
  with no interface, and thin shells around it.
- [rust-analyzer](https://github.com/rust-analyzer/rust-analyzer/blob/d7c99931d05e3723d878bea5dc26766791fa4e69/docs/dev/architecture.md):
  limits between crates written down, with what each must not know.
- [Neolink](https://github.com/thirtythreeforty/neolink): a relay of cameras
  with the protocol of the brand in a crate apart from the server.
- [Retina](https://github.com/scottlamb/retina): RTSP as a library, with no
  opinion about what is done with the pictures.
