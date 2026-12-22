# Decisions

Alternatives deliberately left out, kept so they are not proposed again without
new context. If the assumptions behind a decision change, update the entry and
explain the change in the pull request.

## Decoder startup failure

Going on when the thread of a decoder cannot start (`crates/playback/src/live.rs`)
was considered and left out. It only happens when the system has run out of
resources, and the network side would have to learn about it too, or it would
hide the error and reconnect forever.

## Limit to queued PTZ orders

A limit to the PTZ orders waiting was considered and left out. They come from
clicks, and dropping a stop would leave the camera moving.

## DVRIP message size

Reducing the DVRIP message limit below 4 MB was considered and left out: 4 MB is
already a fair limit for a connection.

## More lints and a pinned toolchain

More lints or a `rust-toolchain.toml` were considered and left out.
`rust-version` in `Cargo.toml` and Clippy without warnings already cover the
intended constraints.

## Yoosee cloud access

Reaching Yoosee/Gwell cameras through the maker's cloud was considered and left
out for now. Public analysis of the app shows the newer IoTVideo family gates the
P2P session behind a key issued by the cloud after an account login, and keeps app
identity keys inside the official app; the legacy Gwell family's password check may
be computable from the device password instead. No route using only the serial
number and the device's own password is known, unlike XMEye, Intelbras Cloud and
Easy4IP. The local RTSP/ONVIF path is implemented. Revisit the cloud only with
captures from owned hardware and a decision on accepting account-based access; see
[the cloud notes](../protocols/yoosee-cloud.md) and
[the local protocol notes](../protocols/yoosee.md).

## Telling the cameras of a recorder apart

The app keeps the proportion of the large picture for each channel, not for each
camera, so a replaced camera may show out of proportion in the grid. Now that is
noticed only if the new camera sends small pictures of another size, or once it
is enlarged.

Knowing which camera is in each channel, by its serial number or address, would
solve it. This is postponed, not refused: it is still to find out what recorders
tell about the cameras of their channels.
