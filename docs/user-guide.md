# User guide

This guide covers using Caracal. For the project overview and quick start, see
the [README](../README.md). For build and development details, see the
[development guide](development.md).

## Devices and saved data

Devices are saved in `caracal/devices.json` under the user's configuration
folder. Passwords are kept only in the operating system's vault: Secret Service
(GNOME Keyring, KWallet), macOS Keychain, Windows Credential Manager or Android
Keystore. Without a vault, the app asks for the password once per session.

Adding a device also searches the local network for it:

- XMEye/Sofia recorders answer by broadcast to UDP port 34569. A firewall must
  let replies in: Windows asks the first time, while on Linux it may need a rule
  such as `sudo ufw allow 34569/udp`.
- Dahua/Intelbras discovery uses UDP port 37810.
- Arenti/Laxihub cameras are not found yet: type their address.

The search does not cross routers or VLANs; type the address in that case.

Manual entry offers a protocol choice when the build includes more than one
driver. Discovered devices and QR codes carry the driver that matched them.

The list shows the last picture of each device, and whether it is a recorder or
a camera by itself, going by how many channels it told the last time. The
picture is taken from the first camera each time the device is opened, and kept
in the folder `previews` next to `devices.json`, for this user only. It goes
away with the device, and a choice in the settings keeps none.

## Views

Besides the devices, the list has views: channels of any of the devices
together, in the order they are chosen. A view works as if it were a recorder,
with the same screens: live pictures, events of its channels only, recordings,
downloads and movement.

A view keeps only which channels it has, their order and how many are shown per
page. What is chosen for a camera, such as its model, stays with its device and
is the same everywhere. A device that does not answer stops only its own
channels. When a device is removed, the places of its channels stay vacant until
others are chosen for them. To choose channels without connecting,
`devices.json` has the names that each device told the last time.

## Live view and controls

To skip the device list, set `CARACAL_HOST`, `CARACAL_USER` and
`CARACAL_PASSWORD`. An argument (`caracal 1`) then starts with that channel
enlarged.

Click a camera to enlarge it. Then the wheel or a pinch zooms, dragging moves
the picture and a double click toggles the zoom. The arrow keys change page or
camera, F11 is full screen and Esc goes back.

The sections of a device are always in the same place: live, events, recordings
and channels, where the cameras are chosen, ordered (by dragging the dots at
their left, or with the arrows) and paged. With room to spare they are at the
left and open beside the pictures, as on a computer or a tablet lying down. With
less, as on a phone, they are at the bottom and take the whole screen. The mouse
can also drag the pictures themselves to another place.

Each device shows 6 cameras per page, or as many as chosen for it, up to 16: the
arrows, or a finger to the side, go from one page to another. Beside an enlarged
camera there are at most 6, with pages of their own, and only those on screen
are asked of the device. What acts on the enlarged camera shows over its picture
when the pointer moves, or just below it on a phone. It fades in and out, unless
the settings say otherwise.

Some cameras squeeze the small pictures. They are shown in 16:9 until the camera
is enlarged for the first time, and from then on in the proportion of the large
picture, which the app keeps for each channel. If the small pictures change
size, the camera may be another one, and it starts over.

While the window has the focus, or the app is on the screen of a phone, the
screen stays on: there is neither screen saver nor automatic lock. The settings
can turn that off. On Linux it takes a desktop that answers to
`org.freedesktop.ScreenSaver`, such as GNOME and KDE.

The enlarged camera can also be heard (speaker button or M) and photographed in
full resolution (camera button or S). Pictures go to `Caracal` in the pictures
folder or, on Android 10 and newer, to the gallery.

Without a GPU the app draws on the CPU, which takes far more of it. On Android,
up to the number of hardware decoders the phone offers, streams use MediaCodec;
the rest are decoded in software.

## PTZ

Cameras that can move get a button with four arrows, which shows the controls:
hold one to move, and the number in the middle is the speed.

A camera connected directly tells whether it moves. Recorders accept the
commands for any camera and do not know which ones obey, so there the buttons
stay hidden until you say so, once, in the settings of the camera: the sliders
next to it in the list of cameras. The same place has optical zoom, focus and
diagonal movement, which many cameras ignore.

Cameras of the same model share these settings, also across devices, except for
those set to be different.

## Device details, settings and backups

"About the device", at the top of the list of cameras, and the settings of each
camera show how the device is set up. What the device does not tell, or tells in
a way the app does not know, is left out.

What has a pencil can be changed in the device:

- the names of the cameras;
- the video, only to what the device says it can do;
- the detection of motion and people;
- when to record and its weekly schedule;
- the clock;
- what to do when the disk is full.

Before a change, the app copies the old settings to the folder `backups`, next
to its list of devices, and without that copy it changes nothing (the clock has
none). Afterwards it reads them again, since some devices accept a change and
ignore it.

"About the device" also restarts it and saves whole copies of the settings
(names, video, detection and recording, but not the network or the users) to
`backups/<device>/whole copies`. To put one back, the app first shows the parts
that differ, and you choose which ones; what the device had is copied first, as
before a change. A copy only goes back to a device of the same model and number
of channels.

"Advanced settings…" shows the rest as the text (JSON) the device keeps, for
those who know it. Only values can change there, each to one of the same kind;
the app shows what changes before writing, and copies and reads again as with
any change.

The details, settings and advanced editor are currently available for
XMEye/Sofia devices only. They are not implemented for Dahua/Intelbras yet.

## Recordings

"Recordings" shows what the device recorded from the enlarged camera, or lets
you choose one: a calendar with the days that have recordings, open on today,
and for the chosen day a timeline (blue continuous, orange motion, red sensor)
and the list of files.

A file plays in the place of the live picture, with pause, 10 seconds back or
forward and 1× to 8×, and the next file follows. Under it, the timeline of the
day: touch it to go to a time, drag it to go along, zoom from the whole day to 5
minutes (mouse wheel, two fingers or the buttons), and jump to the previous or
next motion. If the device sends only as fast as it recorded, the app finds out in
about 10 seconds, goes back to 1× and turns the speed button off. Others send as fast as the app reads, so the app reads a
little ahead of the pictures, up to 8 MB, and asks for the next file a few
seconds before the current one ends.

The arrow beside each file keeps it as an MP4 in the videos folder (`Caracal` in
it; on Android, `Movies/Caracal` in the gallery). The video is kept as the
camera encoded it, so it costs little and loses nothing; the sound becomes AAC,
which MP4 players expect.

The scissors under the picture keep only a part: drag its two ends in the
timeline, or set them where the picture is. A part may go across files, and
leaves out what was not recorded; it starts at the key frame the device sends
for that time, a little before or after. Files are downloaded one at a time, and
the list shows how far it is. If the device hangs up, it goes on from the last
key frame; what is not finished is removed.

Recordings playback and download are available for XMEye/Sofia, for
[Arenti/Laxihub with an account](#events-and-recordings) and for
Dahua/Intelbras on the local network. Dahua/Intelbras playback needs absolute
keyframe timestamps and a known fixed device UTC offset with DST disabled;
otherwise it reports `Unsupported` rather than inventing times. Playback speed
depends on the recorder's rate control, and real-device validation is still
pending.

## Events

While a device is open, a camera with something going on gets an orange outline
that says what it is, and "Events" lists the latest ones. Click one to see its
recording from 5 seconds before, or use the button beside it to see the camera
live.

What the device is still recording cannot be played yet, so the live picture
stays. The device does the detecting, so it has to be set up there. Hidden
cameras do not count, and nothing is received while the app is closed or, on
Android, in the background.

## Language and appearance

The interface is in English and Portuguese, after the system or as chosen in the
settings ("Settings"), which also choose between light and dark.

To add a language, copy `crates/ui/lang/pt/LC_MESSAGES/nvr-ui.po`, translate it
and add its name to `crates/ui/ui/settings.slint` and
`crates/ui/src/language.rs`; a test finds missing texts.

## Through the cloud

Cloud access is experimental, for XMEye/Sofia and for Dahua/Intelbras devices, and
with an account for [Arenti and Laxihub cameras](#arenti-and-laxihub-cameras).

While live pictures come this way, *cloud* shows beside the name of the camera.

In the form of a device, *Also through the XMEye cloud* or *Also through the
Intelbras Cloud / Easy4IP cloud* takes its cloud number, which is the serial
number on its label; connecting once on the local network fills it in. No
account and no key of the maker's app are needed in these. When the
address does not answer, the app then asks the maker's servers where the device
is, by that number alone.

For XMEye, both ends say hello to each other at once, which opens a way through
their routers. Where none opens, as on many mobile networks, a server of the
maker passes everything on: slower, and through it devices send only the
smaller stream, which the enlarged camera then shows. The way that worked is
tried first the next time.

For Dahua/Intelbras, an Intelbras recorder is looked for on Intelbras Cloud and
a Dahua one on Easy4IP, both at once, as which one a device uses cannot be
known before reaching it. The tunnel always goes through the servers of the
maker; it reaches the same HTTP and RTSP ports of the device, so channels, live
video, PTZ, events and recordings work as on the local network. Through it the
smaller stream is the better choice. Some devices ask for a password for cloud
access, which is not supported yet. Neither cloud has been tested on real
hardware by this project yet.

The cloud that reached the device is remembered with it: the connections after
the first take that same one directly, without asking the other. The app
chooses again when the cloud number changes, or when the device is removed and
added back.

On Android, *Read the QR code of the device* fills in the form from the code on
its label. Newer codes also hold the user and password, so do not share a
picture of yours. Nothing the camera sees is kept or sent, and connecting is up
to you.

What goes through is the device's own protocol as on the local network, with
its own user and password, and no more protection: anyone on the way, the
maker's servers included, could see the video. Use a strong password. The
servers belong to the maker and may change at any time; a VPN is the sure way.
Learned from [xmeye-cloud](https://github.com/derivia/xmeye-cloud) (MIT,
Lorran), [homebridge-intelbras-cloud](https://github.com/italofialho/homebridge-intelbras-cloud)
(Apache-2.0), [dahua-p2p-bridge](https://github.com/ducdt1298/dahua-p2p-bridge)
(MIT) and [dh-p2p](https://github.com/khoanguyen-3fc/dh-p2p) (MIT).

## Arenti and Laxihub cameras

Only those that stay plugged in: battery cameras and doorbells do not offer what the
app needs.

### At home

Not tested with a real camera yet.

1. In the Arenti or Laxihub app, open the settings of the camera, then *Advanced
   Features > Onvif settings*. Turn it on and choose a password.
2. In Caracal, add a device by hand with the protocol *Arenti / Laxihub*, the address
   that the other app shows, the user `admin` and that password, which is not the one
   of your Arenti account.
3. Reserve the address of the camera in your router, so that it does not change.

The video comes straight from the camera and never goes out to the internet. There is
live video with sound. Events and recordings need the account too.

### Away from home

In the form of the camera, turn on *Also with the Arenti account* and give the email,
the password and the country of the account. If it has other cameras, give also the
name this one has in the Arenti app. Each camera is a device of its own; to see them
together, put them in a view.

- **The address always comes first.** While the camera answers there, live video does
  not use the account. When it does not, the picture comes by the account, with
  *cloud* beside the name. The app keeps looking, and goes back to the address by
  itself, usually in less than half a minute, with no cut in the picture.
- If the camera refuses the password of ONVIF, the app says so and does not turn to
  the account.
- If the address of the camera changes, the app no longer finds it at home and uses the
  internet: this is why it should be reserved in the router.
- By the account the app connects straight to the camera whenever it can. Only when that
  fails does the video go through a server of the maker.

### Events and recordings

Both need the account, also at home.

- **Events** arrive up to about 15 seconds late. The camera does the detecting, so motion
  has to be turned on in the Arenti app. If something else logs in with the same account,
  they stop for 5 minutes.
- **Recordings** are those in the card of the camera, not those of a paid plan. Only one
  plays or downloads at a time for each camera, so a download takes the place of the one
  that plays, and the picture goes back to live.
- Events are marked in orange in the timeline of each day. The cloud only tells when they
  start, so each mark is 30 seconds long. Without internet the recordings have no marks.
- Some cameras send recordings only as fast as they were recorded. A part of 10 minutes
  takes 10 minutes to download from those, and they play only at 1×, with a pause of up
  to 2 seconds every 2 minutes.
- At home only the notice of an event and the introduction to the camera go by the
  internet. The video of a recording stays in the local network, or else the app shows an
  error. This was not tested at home yet.

**Use a second account.** Each login ends the one before, so with your main account the
Arenti app and Caracal would log each other out. Make another in the Arenti app and
share the cameras with it.

With the address left empty, the device is the account itself, and shows all its
cameras. The video then goes over the internet also at home.

The login of the account is encrypted, but take the video as if it were not. This way in is not
official: the maker may change or block it at any time.

## Security and network

DVRIP is not encrypted. Use it on a trusted network or a VPN, and never expose
port 34567 to the internet.

Dahua/Intelbras recorders use HTTP/HTTPS Digest/Basic for CGI, RTSP for live
video, UDP 37810 for discovery and optionally TCP 5000/37777 for the RPC2
fallback. Redirects from HTTP to HTTPS are followed, and self-signed recorder
certificates are accepted.

HTTPS is optional and not available on every device. When the recorder supports
it, HTTPS encrypts the transport, but accepting a self-signed certificate means
the recorder's identity is not verified. This protects against passive
eavesdropping on the local network, not against an active man-in-the-middle, so
a trusted network or VPN is still the safer choice. HTTP Digest/Basic
authentication and RTSP do not encrypt video or credentials by themselves.

The Dahua/Intelbras driver supports LAN discovery, channels, live video with
audio, PTZ/presets, events and recording playback/download on the LAN, and the
same through Intelbras Cloud or Easy4IP by the device's serial number. The
device/camera details screen and changing settings are not implemented yet;
those remain XMEye/Sofia only. See the [Intelbras Cloud](protocols/intelbras-cloud.md)
and [Easy4IP](protocols/easy4ip.md) notes for how each tunnel works and its
limits.
Repeated wrong logins can lock the account: use
these protocols on a trusted network or a VPN, and never expose ports 80, 554,
5000, 37777 or 37810 to the internet.

The legacy binary protocol on TCP 37777 is not implemented yet; devices without
the HTTP CGI service get only partial capabilities through RPC2 (identity,
channels and RTSP live video). Event names and which events a firmware sends
for `codes=[All]` still need validation on real devices; unknown event names
are reported as `Other(name)` and may include internal device events on some
firmware.

Cloud access has the same protection as DVRIP on the local network, with no
additional encryption; the maker's servers can see the traffic. Use a strong
password, and prefer a VPN.
