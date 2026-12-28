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

## Telling the cameras of a recorder apart

The app keeps the proportion of the large picture for each channel, not for each
camera, so a replaced camera may show out of proportion in the grid. Now that is
noticed only if the new camera sends small pictures of another size, or once it
is enlarged.

Knowing which camera is in each channel, by its serial number or address, would
solve it. This is postponed, not refused: it is still to find out what recorders
tell about the cameras of their channels.

## Accounts and app keys of a maker's cloud

Clouds that want an account of the maker and the keys of its app were left out before: they
depend on what the maker may change or block, and the keys end up in this repository.

Arenti and Laxihub are an exception. Their cameras have no other way in from outside than a VPN,
which does not serve everyone, and the cloud has no access by serial number alone. So:

- it is off unless the user turns it on, and marked as experimental;
- the address of the camera always comes first, and no video leaves the local network while it
  answers. Only events, and the introduction to the recordings, go by the cloud then;
- the relay of the maker is the last resort, after a direct way;
- the keys are those that tell which app it is, the same in every copy of it. They open nothing
  without the account of the user.

Events are asked for every 15 seconds. The cloud can also tell them at once, by MQTT, but it takes
one connection for each account: Caracal and the Arenti app would cut each other off.
