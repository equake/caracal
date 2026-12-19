use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::task::JoinHandle;
use tokio::time::timeout;

use crate::{Demuxer, Error, Frame, Result, encode, msg, read_packet, sofia_hash};

const REPLY_TIMEOUT: Duration = Duration::from_secs(10);
/// Devices out of stream slots accept the request and then send nothing.
const MEDIA_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone)]
pub struct LoginInfo {
    pub session: u32,
    pub channels: u16,
    pub device_type: String,
    pub keepalive: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamType {
    Main,
    Extra1,
}

impl StreamType {
    fn name(self) -> &'static str {
        match self {
            Self::Main => "Main",
            Self::Extra1 => "Extra1",
        }
    }
}

/// A logged-in connection.
pub struct Connection<S> {
    io: S,
    seq: u32,
    info: LoginInfo,
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> Connection<S> {
    pub async fn login(mut io: S, user: &str, password: &str) -> Result<Self> {
        let body = json!({
            "EncryptType": "MD5",
            "LoginType": "DVRIP-Web",
            "UserName": user,
            "PassWord": sofia_hash(password),
        });
        io.write_all(&encode(0, 0, msg::LOGIN, &json_body(&body)?)).await?;
        let resp = read_reply(&mut io, msg::LOGIN + 1).await?;
        if let Err(Error::Ret(code)) = check_ret(&resp) {
            return Err(Error::Login(code));
        }
        // Some firmware appends a space to key names.
        let field = |name: &str| resp.get(name).or_else(|| resp.get(format!("{name} ")));
        let session = field("SessionID")
            .and_then(Value::as_str)
            .and_then(|s| u32::from_str_radix(s.trim_start_matches("0x"), 16).ok())
            .ok_or(Error::Malformed("session id"))?;
        let number = |name: &str, default: u64| {
            field(name).and_then(Value::as_u64).filter(|n| *n > 0).unwrap_or(default)
        };
        let info = LoginInfo {
            session,
            channels: number("ChannelNum", 1).min(256) as u16,
            device_type: field("DeviceType")
                .and_then(Value::as_str)
                .unwrap_or("XMEye")
                .trim()
                .into(),
            keepalive: Duration::from_secs(number("AliveInterval", 20).min(300)),
        };
        Ok(Self { io, seq: 1, info })
    }

    pub(crate) fn into_parts(self) -> (S, u32, LoginInfo) {
        (self.io, self.seq, self.info)
    }

    /// What it runs over.
    pub fn io(&self) -> &S {
        &self.io
    }

    pub fn info(&self) -> &LoginInfo {
        &self.info
    }

    /// Sends a request and returns the whole reply after checking `Ret`.
    pub async fn request(&mut self, id: u16, name: &str, body: Option<Value>) -> Result<Value> {
        let mut req = json!({ "Name": name, "SessionID": session_hex(self.info.session) });
        if let Some(body) = body {
            req[name] = body;
        }
        self.send(id, &req).await?;
        let resp = read_reply(&mut self.io, id + 1).await?;
        check_ret(&resp)?;
        Ok(resp)
    }

    /// Changes a setting. Returns whether the device has to be restarted for it to count.
    pub async fn change(&mut self, id: u16, name: &str, value: Value) -> Result<bool> {
        match self.request(id, name, Some(value)).await {
            Ok(_) => Ok(false),
            // Saved, until the next start.
            Err(Error::Ret(602 | 603)) => Ok(true),
            Err(e) => Err(e),
        }
    }

    pub async fn channel_titles(&mut self) -> Result<Vec<String>> {
        let resp = self.request(msg::CHANNEL_TITLE_GET, "ChannelTitle", None).await?;
        let titles = resp.get("ChannelTitle").and_then(Value::as_array);
        Ok(titles
            .into_iter()
            .flatten()
            .map(|t| t.as_str().unwrap_or_default().to_owned())
            .collect())
    }

    /// The model, as the maker names it.
    pub async fn hardware(&mut self) -> Result<Option<String>> {
        match self.request(msg::SYSTEM_INFO, "SystemInfo", None).await {
            Ok(resp) => {
                let name = resp["SystemInfo"]["HardWare"].as_str().unwrap_or_default().trim();
                Ok(Some(name.chars().take(64).collect()).filter(|n: &String| !n.is_empty()))
            }
            Err(Error::Ret(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The serial number, which also names the device in the maker's cloud.
    pub async fn serial(&mut self) -> Result<Option<String>> {
        match self.request(msg::SYSTEM_INFO, "SystemInfo", None).await {
            Ok(resp) => {
                let serial = resp["SystemInfo"]["SerialNo"].as_str().unwrap_or_default().trim();
                let fits = (8..=64).contains(&serial.len())
                    && serial.bytes().all(|b| b.is_ascii_alphanumeric());
                Ok(fits.then(|| serial.to_owned()))
            }
            Err(Error::Ret(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Starts live video. The connection is dedicated to it from here on.
    pub async fn monitor(mut self, channel: u16, stream: StreamType) -> Result<Monitor<S>> {
        let action = |action: &str| {
            json!({
                "Action": action,
                "Parameter": {
                    "Channel": channel,
                    "CombinMode": "NONE",
                    "StreamType": stream.name(),
                    "TransMode": "TCP",
                },
            })
        };
        self.request(msg::MONITOR_CLAIM, "OPMonitor", Some(action("Claim"))).await?;
        let start = json!({
            "Name": "OPMonitor",
            "SessionID": session_hex(self.info.session),
            "OPMonitor": action("Start"),
        });
        self.send(msg::MONITOR_START, &start).await?;

        let (reader, writer) = tokio::io::split(self.io);
        Ok(Monitor {
            reader,
            demux: Demuxer::default(),
            keepalive: tokio::spawn(keepalive(writer, self.seq, self.info)),
        })
    }

    pub(crate) async fn send(&mut self, id: u16, body: &Value) -> Result<()> {
        let wire = encode(self.info.session, self.seq, id, &json_body(body)?);
        self.seq = self.seq.wrapping_add(1);
        Ok(self.io.write_all(&wire).await?)
    }
}

/// Live media of one channel. Dropping it closes the connection.
pub struct Monitor<S> {
    reader: ReadHalf<S>,
    demux: Demuxer,
    keepalive: JoinHandle<()>,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Monitor<S> {
    /// `None` when the device closed the stream. Not cancel-safe.
    pub async fn next_frame(&mut self) -> Result<Option<Frame>> {
        let read = async {
            loop {
                if let Some(frame) = self.demux.next_frame() {
                    return Ok(Some(frame));
                }
                let (header, body) = match read_packet(&mut self.reader).await {
                    Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
                        return Ok(None);
                    }
                    other => other?,
                };
                if header.id == msg::MONITOR_DATA {
                    self.demux.push(&body);
                }
            }
        };
        timeout(MEDIA_TIMEOUT, read).await.map_err(|_| Error::Timeout("no media from device"))?
    }
}

impl<S> Drop for Monitor<S> {
    fn drop(&mut self) {
        self.keepalive.abort();
    }
}

pub(crate) async fn keepalive<S: AsyncWrite>(
    mut writer: WriteHalf<S>,
    mut seq: u32,
    info: LoginInfo,
) {
    let body = json!({ "Name": "KeepAlive", "SessionID": session_hex(info.session) });
    let Ok(body) = json_body(&body) else { return };
    loop {
        // Margin against the device's own deadline.
        tokio::time::sleep(info.keepalive / 2).await;
        if writer.write_all(&encode(info.session, seq, msg::KEEPALIVE, &body)).await.is_err() {
            return;
        }
        seq = seq.wrapping_add(1);
    }
}

pub(crate) fn session_hex(session: u32) -> String {
    format!("0x{session:08X}")
}

pub(crate) fn json_body(v: &Value) -> Result<Vec<u8>> {
    let mut b = serde_json::to_vec(v)?;
    b.extend_from_slice(b"\n\0");
    Ok(b)
}

pub(crate) async fn read_reply<R: AsyncRead + Unpin>(r: &mut R, id: u16) -> Result<Value> {
    let read = async {
        loop {
            let (header, body) = read_packet(r).await?;
            // Pushes and late replies may be interleaved.
            if header.id == id {
                return Ok(serde_json::from_slice(trim_padding(&body))?);
            }
            log::debug!("ignoring message {} while waiting for {id}", header.id);
        }
    };
    timeout(REPLY_TIMEOUT, read).await.map_err(|_| Error::Timeout("no reply from device"))?
}

/// Bodies end in `\n\0`, sometimes with extra padding.
pub(crate) fn trim_padding(b: &[u8]) -> &[u8] {
    let end = b.iter().rposition(|c| *c != 0 && !c.is_ascii_whitespace()).map_or(0, |i| i + 1);
    &b[..end]
}

pub(crate) fn check_ret(v: &Value) -> Result<()> {
    match v.get("Ret").and_then(Value::as_i64) {
        Some(100 | 515) | None => Ok(()),
        Some(code) => Err(Error::Ret(code)),
    }
}
