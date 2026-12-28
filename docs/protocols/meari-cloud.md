# Meari cloud (Arenti, Laxihub)

What `crates/meari` relies on. It is not official: the login, the signaling and the frames follow
[Ha-CloudEdge-Meari](https://github.com/ajeanney/Ha-CloudEdge-Meari) (MIT). What is below was
measured on two mains-powered Arenti cameras in December 2026, and other models may differ.

Not built for iOS: its TLS needs the tools of Apple, as that of the Dahua driver does. There the
driver has no cloud.

## Ways to the camera

- **The direct way comes first, and the relay is the last resort.** The camera is refused by the
  relay until no direct way is found in 2 s, or one is found but brings nothing in 5 s. If one
  appears while the relay is in use, the camera is told to leave the relay.
- By the relay, a camera adds one byte after the end of most datagrams, **and it can have any
  value**. Those taken as damaged are sent again for ever, and no picture gets whole. With the byte
  left out, two cameras at once had 13 to 14 pictures a second each by the relay alone, with
  nothing lost, for 25 s twice. The camera has to be asked by its own relay too: by its public
  address alone nothing came.
- **Requests have to wait for the checks.** For about 0.2 s after the first check goes through, the
  camera takes no notice of requests. One of the two then also left the session, about one in three
  times, and never answered again, not even to checks. Waiting 250 ms before the first hello gave
  pictures 15 times of 15, and none of the first requests were ignored.
- With checks going out every 30 ms, a camera that is silent for 1 s is gone. Asking again does
  not help, but another session does.

## Pictures

- `START` with another stream number changes the size **in the same session**, from a keyframe on,
  in 0.1 to 0.4 s. A new session takes about 2 s. So there is one session for each camera, shared
  by all who watch it, and it is kept for 3 s after the last one leaves.
- `START` with the same number brings a keyframe at once. They are about 4 s apart otherwise.
- **The camera stops sending about 118 s after the start**, with no warning, and `START` does not
  bring it back. Another session is made at 95 s, and takes over at its first keyframe.

## Recordings

What is on the card of the camera, over a session of its own like the live one. The commands
follow what [a proposal to the same project](https://github.com/ajeanney/Ha-CloudEdge-Meari/pull/105)
saw an app do. Nothing in the camera is changed.

- A request is the same as for live video, with a body: its length is signed too. `0x8000` has a
  web request to `/devices/record/search_by_month` or `search_by_day`, answered by `0x8001` with
  JSON. A day with nothing is error 500.
- Both cameras record all the time, and tell a day as one recording. They do not tell the kind.
- `0x131A` plays from a time on, to the second, also in the middle of a recording. The time in each
  picture is of the same clock in every session, so sessions can be joined with nothing missing.
- **One camera sends about 9 times faster than it recorded, and the other only as fast as it
  recorded.** With that one, playing faster does not work and an hour takes an hour to download.
  Both took no notice of command 4 of `0x131A`, which in the similar protocol of TUTK is to go
  faster.
- A camera waits for who does not read: with the KCP window closed for 10 s, nothing was lost.
- It also stops at about 118 s after the session opened, and asking again before that does not
  help. **A second session gets nothing while one plays**: in 12 tries, with 1 to 4 sessions, only
  the first had pictures. One opened ahead had them about 12 s after it opened, even with the other
  closed. Closing one and only then opening another took 2.1 to 2.4 s, 4 times of 4. So at 108 s
  the session is closed at a keyframe, and another goes on from it. That is a pause of about 2 s
  for a camera that sends only as fast as it recorded; for the other there is video read ahead.
- To jump, `0x131A` is sent again **in the same session**: the first picture took 0.2 to 0.8 s in
  one camera and 0.4 to 1.5 s in the other, against about 2 s for a new session. What was on its
  way from the old place comes first, so all before the answer `0x131B` is left out.
- **Searching in another session may stop what plays**, with no word of it: once in 8 searches by
  day and never in 8 by month, on the camera that sends faster. A single search did not in two tries,
  nor did only having another session. Asked again in the same session, it went on in about a second,
  so that is done after 4 s with nothing. Pauses of up to 2.7 s are usual there.
- Live video goes on beside it. A download stops the recording of the same camera that plays, and
  comes in one part.
- For a camera at its address, only its private address is taken (`Ways::OnlyLocal`): neither the
  relay nor a public address. The internet only introduces both sides. **Not tried yet.**

## Events

`GET /v3/app/event/list` has the messages of a camera in a day, also those already read in the
app. It is asked every 15 s. What is there at first is not told as news.

- The type was 1 for all seen so far, which others call PIR, on cameras that have no such sensor.
  It is taken as motion, as is 2. 11 and 20 are a person. `msgAiType` may tell more: it is in the
  log, with `RUST_LOG=nvr_driver_arenti=debug`.
- The same list, by day, gives the marks in the timeline of the recordings, as the camera tells
  nothing of them. Several cameras and days are asked for at once, up to 4.
- One camera had events up to 7 days before and none 10 days before, so older days may have no
  marks. The other had none in a month.
- The time is by the clock of the camera. The day asked for is that of the computer, so a camera in
  another time zone may miss some around midnight.
- Error 1023 means that something else logged in with the account. The next login waits 5 minutes,
  unless a camera is opened before.

## Account

- Each login ends the one before of the same account, also in the official app.
- The country is asked for, and goes with its telephone prefix (`country.rs`), as the server of the
  account depends on it. Only Brazil was tried.
- Error 1017 is a wrong password and 1018 an account that does not exist. Neither is tried again.
