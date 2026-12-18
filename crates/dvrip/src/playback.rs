//! Recorded files, sent over a second connection.
//!
//! The second connection claims the playback with the session of the first, which then
//! starts it. Learned from vms-next (MIT, Wenderson Rodrigues).

use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt};
use tokio::sync::oneshot;
use tokio::time::timeout;

use crate::client::{Connection, check_ret, json_body, read_reply, session_hex};
use crate::{Demuxer, Error, Frame, Result, encode, msg, read_packet};

/// Some devices take long to find the file.
const MEDIA_TIMEOUT: Duration = Duration::from_secs(15);

/// A recorded file being received. Dropping it stops it on the device.
pub struct Playback<S> {
    media: S,
    demux: Demuxer,
    ended: bool,
    /// Dropping it tells the first connection to stop.
    _stop: oneshot::Sender<()>,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Connection<S> {
    /// Plays `file` from `from` to `to`, times as the device writes them, on `media`: a new
    /// connection to the same device, not logged in. This connection is dedicated to it from
    /// here on.
    ///
    /// The device sends as fast as it can, or as fast as the reader takes it; some only in
    /// real time.
    pub async fn play(
        mut self,
        mut media: S,
        file: &str,
        from: &str,
        to: &str,
    ) -> Result<Playback<S>> {
        let body = |action: &str| {
            json!({
                "Action": action,
                "Parameter": {
                    "PlayMode": "ByName",
                    "FileName": file,
                    "StreamType": 0,
                    "Value": 0,
                    "TransMode": "TCP",
                    "IntelligentPlayBack": 0,
                },
                "StartTime": from,
                "EndTime": to,
            })
        };
        let session = self.info().session;
        let claim = json!({
            "Name": "OPPlayBack",
            "SessionID": session_hex(session),
            "OPPlayBack": body("Claim"),
        });
        media.write_all(&encode(session, 0, msg::PLAYBACK_CLAIM, &json_body(&claim)?)).await?;
        check_ret(&read_reply(&mut media, msg::PLAYBACK_CLAIM + 1).await?)?;
        let stop =
            match self.request(msg::PLAYBACK, "OPPlayBack", Some(body("DownloadStart"))).await {
                Ok(_) => "DownloadStop",
                Err(Error::Ret(code)) => {
                    log::debug!("no fast playback (Ret {code}), in real time");
                    self.request(msg::PLAYBACK, "OPPlayBack", Some(body("Start"))).await?;
                    "Stop"
                }
                Err(e) => return Err(e),
            };
        let (tx, rx) = oneshot::channel();
        tokio::spawn(keep(self, body(stop), rx));
        Ok(Playback { media, demux: Demuxer::default(), ended: false, _stop: tx })
    }
}

/// Keeps the first connection alive, and stops the playback at the end.
async fn keep<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    conn: Connection<S>,
    stop: Value,
    ended: oneshot::Receiver<()>,
) {
    let (io, mut seq, info) = conn.into_parts();
    let session = session_hex(info.session);
    let (mut reader, mut writer) = tokio::io::split(io);
    // Replies must be read, or they fill the connection.
    let drain = tokio::spawn(async move { while read_packet(&mut reader).await.is_ok() {} });
    let body = |name: &str, value: Option<&Value>| {
        let mut v = json!({ "Name": name, "SessionID": session });
        if let Some(value) = value {
            v[name] = value.clone();
        }
        json_body(&v)
    };
    let Ok(alive) = body("KeepAlive", None) else { return };
    let mut tick = tokio::time::interval(info.keepalive / 2);
    tick.tick().await;
    tokio::pin!(ended);
    loop {
        tokio::select! {
            _ = tick.tick() => {
                let wire = encode(info.session, seq, msg::KEEPALIVE, &alive);
                if writer.write_all(&wire).await.is_err() {
                    break;
                }
                seq = seq.wrapping_add(1);
            }
            _ = &mut ended => {
                if let Ok(stop) = body("OPPlayBack", Some(&stop)) {
                    let wire = encode(info.session, seq, msg::PLAYBACK, &stop);
                    let _ = timeout(Duration::from_secs(2), writer.write_all(&wire)).await;
                    // Time for the device to read it before the connection closes.
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
                break;
            }
        }
    }
    drain.abort();
}

impl<S: AsyncRead + AsyncWrite + Unpin> Playback<S> {
    /// `None` at the end of the file. Not cancel-safe.
    pub async fn next_frame(&mut self) -> Result<Option<Frame>> {
        let read = async {
            loop {
                if let Some(frame) = self.demux.next_frame() {
                    return Ok(Some(frame));
                }
                if self.ended {
                    return Ok(None);
                }
                let (header, body) = match read_packet(&mut self.media).await {
                    Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        return Ok(None);
                    }
                    other => other?,
                };
                if header.id == msg::PLAYBACK_DATA {
                    // An empty message ends the file.
                    self.ended = body.is_empty();
                    self.demux.push(&body);
                }
            }
        };
        timeout(MEDIA_TIMEOUT, read)
            .await
            .map_err(|_| Error::Timeout("no recording from device"))?
    }
}
