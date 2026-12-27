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

## Account

- Each login ends the one before of the same account, also in the official app.
- The country is asked for, and goes with its telephone prefix (`country.rs`), as the server of the
  account depends on it. Only Brazil was tried.
- Error 1017 is a wrong password and 1018 an account that does not exist. Neither is tried again.
