//! Fake Arenti/Laxihub camera for tests and benchmarks: ONVIF and RTSP.
//!
//! The RTSP side answers as a Laxihub M3-TY did, in the log of
//! <https://github.com/AlexxIT/go2rtc/issues/7>. The ONVIF side is a guess from the
//! standard. Both have their own framing and logins instead of those of `nvr-rtsp` and
//! `nvr-onvif`, so a bug in the client cannot cancel itself out.

use std::io;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use anyhow::{Result, bail};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use md5::{Digest as _, Md5};
use sha1::Sha1;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Of the RTSP login, as the camera sends it.
const REALM: &str = "admin";
const NONCE: &str = "40034ecb68047f67a31d1317fa53189d";
const SESSION: &str = "00000067";
const MAX_RTP: usize = 1200;
/// An address that is not this one: clients must stay with the one they know.
const WRONG_HOST: &str = "192.0.2.1";

/// Where the first stream is, on the cameras known.
pub const MAIN: &str = "/Streaming/Channels/101";
pub const SUB: &str = "/Streaming/Channels/102";

#[derive(Debug, Default)]
pub struct Clip {
    frames: Vec<Vec<u8>>,
    fps: u32,
}

impl Clip {
    /// Splits H.264 with start codes at its access unit delimiters.
    pub fn parse(data: &[u8], fps: u32) -> Result<Self> {
        let marker = [0, 0, 0, 1, 9];
        let mut at: Vec<_> = (0..data.len()).filter(|i| data[*i..].starts_with(&marker)).collect();
        if at.is_empty() {
            bail!("the clip needs access unit delimiters (H.264 00 00 00 01 09)");
        }
        at.push(data.len());
        Ok(Self { frames: at.windows(2).map(|w| data[w[0]..w[1]].to_vec()).collect(), fps })
    }
}

/// How ONVIF wants the login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Login {
    /// In the message, with the time.
    Message,
    /// HTTP Digest.
    Http,
}

#[derive(Debug, Clone)]
pub struct Profile {
    pub size: (u32, u32),
    pub encoding: &'static str,
    pub path: &'static str,
}

#[derive(Debug, Default)]
pub struct Stats {
    /// Logins with a wrong password, or with a time too far from that of the camera.
    pub refused: AtomicUsize,
    pub onvif: AtomicUsize,
    pub plays: AtomicUsize,
}

#[derive(Debug, Clone)]
pub struct Sim {
    pub password: String,
    pub model: String,
    pub login: Login,
    /// In seconds, from the real time.
    pub clock: i64,
    pub profiles: Vec<Profile>,
    pub clip: Arc<Clip>,
    /// Where the other side is, told in the addresses of the streams.
    pub rtsp_port: u16,
    pub stats: Arc<Stats>,
}

impl Sim {
    pub fn new(password: &str, clip: Arc<Clip>) -> Self {
        Self {
            password: password.into(),
            model: "Speed 12T".into(),
            login: Login::Message,
            clock: 0,
            profiles: vec![
                Profile { size: (2304, 1296), encoding: "H264", path: MAIN },
                Profile { size: (640, 360), encoding: "H264", path: SUB },
            ],
            clip,
            rtsp_port: 8554,
            stats: Arc::default(),
        }
    }

    fn refuse(&self) {
        self.stats.refused.fetch_add(1, Ordering::Relaxed);
    }
}

struct Request {
    method: String,
    uri: String,
    headers: Vec<(String, String)>,
    body: String,
}

impl Request {
    /// As written, unlike most servers: the camera refuses `Cseq`.
    fn exact(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    fn login(&self, sim: &Sim) -> Option<bool> {
        let login = self.exact("Authorization")?.strip_prefix("Digest ")?;
        let get = |name: &str| {
            login.split(',').find_map(|p| {
                let (key, value) = p.trim().split_once('=')?;
                (key == name).then(|| value.trim_matches('"'))
            })
        };
        let md5 = |text: String| hex(&Md5::digest(text.as_bytes()));
        let who = md5(format!("admin:{REALM}:{}", sim.password));
        let what = md5(format!("{}:{}", self.method, self.uri));
        let good = get("username") == Some("admin")
            && get("nonce") == Some(NONCE)
            && get("uri") == Some(&self.uri)
            && get("response") == Some(&md5(format!("{who}:{NONCE}:{what}")));
        if !good {
            sim.refuse();
        }
        Some(good)
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn challenge() -> String {
    format!(r#"Digest realm="{REALM}", nonce="{NONCE}", stale="FALSE""#)
}

/// `None` at the end.
async fn read(tcp: &mut (impl AsyncRead + Unpin)) -> io::Result<Option<Request>> {
    let mut head = vec![];
    while !head.ends_with(b"\r\n\r\n") {
        match tcp.read_u8().await {
            Ok(byte) if head.len() < 32 * 1024 => head.push(byte),
            Ok(_) => return Err(io::ErrorKind::InvalidData.into()),
            Err(_) => return Ok(None),
        }
    }
    let head = String::from_utf8_lossy(&head);
    let mut lines = head.lines();
    let mut first = lines.next().unwrap_or_default().split_whitespace().map(str::to_owned);
    let (method, uri) = (first.next().unwrap_or_default(), first.next().unwrap_or_default());
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_owned(), v.trim().to_owned()))
        .collect();
    let length = headers.iter().find(|(k, _)| k.eq_ignore_ascii_case("content-length"));
    let length: usize = length.and_then(|(_, v)| v.parse().ok()).unwrap_or(0);
    let mut body = vec![0; length.min(64 * 1024)];
    tcp.read_exact(&mut body).await?;
    let body = String::from_utf8_lossy(&body).into_owned();
    Ok(Some(Request { method, uri, headers, body }))
}

/// On a port of the system's choice.
pub async fn listener() -> Result<(u16, TcpListener)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
    Ok((listener.local_addr()?.port(), listener))
}

pub async fn serve_onvif(sim: Sim, listener: TcpListener) -> Result<()> {
    loop {
        let (mut tcp, _) = listener.accept().await?;
        let sim = sim.clone();
        tokio::spawn(async move {
            if let Ok(Some(request)) = read(&mut tcp).await {
                sim.stats.onvif.fetch_add(1, Ordering::Relaxed);
                let (status, extra, body) = onvif(&sim, &request);
                let answer = format!(
                    "HTTP/1.1 {status}\r\n{extra}Content-Type: application/soap+xml\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = tcp.write_all(answer.as_bytes()).await;
            }
        });
    }
}

fn onvif(sim: &Sim, request: &Request) -> (&'static str, String, String) {
    let envelope = |body: &str| {
        format!(
            r#"<?xml version="1.0"?><s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:t="urn:t"><s:Body>{body}</s:Body></s:Envelope>"#
        )
    };
    let fault = |code: &str, text: &str| {
        let fault = format!(
            "<s:Fault><s:Code><s:Value>s:Sender</s:Value><s:Subcode><s:Value>ter:{code}</s:Value>\
             </s:Subcode></s:Code><s:Reason><s:Text>{text}</s:Text></s:Reason></s:Fault>"
        );
        ("400 Bad Request", String::new(), envelope(&fault))
    };
    let fine = |body: &str| ("200 OK", String::new(), envelope(body));
    let asks = |what: &str| request.body.contains(&format!("<{what} "));
    let now = now() + sim.clock;

    if asks("GetSystemDateAndTime") {
        let (year, month, day) = date(now.div_euclid(86400));
        let time = now.rem_euclid(86400);
        return fine(&format!(
            "<t:UTCDateTime><t:Time><t:Hour>{}</t:Hour><t:Minute>{}</t:Minute><t:Second>{}\
             </t:Second></t:Time><t:Date><t:Year>{year}</t:Year><t:Month>{month}</t:Month>\
             <t:Day>{day}</t:Day></t:Date></t:UTCDateTime>",
            time / 3600,
            time / 60 % 60,
            time % 60
        ));
    }
    match sim.login {
        Login::Http if request.login(sim) != Some(true) => {
            let extra = format!("WWW-Authenticate: {}\r\n", challenge());
            return ("401 Unauthorized", extra, String::new());
        }
        Login::Message if !message_login(sim, &request.body, now) => {
            return fault("NotAuthorized", "Sender not authorized");
        }
        _ => {}
    }
    if asks("GetDeviceInformation") {
        fine(&format!(
            "<t:GetDeviceInformationResponse><t:Manufacturer>Meari</t:Manufacturer>\
             <t:Model>{}</t:Model><t:FirmwareVersion>5.6.6</t:FirmwareVersion>\
             <t:SerialNumber>0</t:SerialNumber></t:GetDeviceInformationResponse>",
            sim.model
        ))
    } else if asks("GetCapabilities") {
        fine(&format!(
            "<t:Capabilities><t:Media><t:XAddr>http://{WRONG_HOST}/onvif/media</t:XAddr>\
             </t:Media></t:Capabilities>"
        ))
    } else if asks("GetProfiles") {
        let profiles: String = sim
            .profiles
            .iter()
            .enumerate()
            .map(|(i, p)| {
                format!(
                    r#"<t:Profiles token="P{i}"><t:Name>p{i}</t:Name><t:VideoEncoderConfiguration><t:Encoding>{}</t:Encoding><t:Resolution><t:Width>{}</t:Width><t:Height>{}</t:Height></t:Resolution></t:VideoEncoderConfiguration></t:Profiles>"#,
                    p.encoding, p.size.0, p.size.1
                )
            })
            .collect();
        fine(&format!("<t:GetProfilesResponse>{profiles}</t:GetProfilesResponse>"))
    } else if asks("GetStreamUri") {
        let wanted = inside(&request.body, "ProfileToken").and_then(|t| t.strip_prefix('P'));
        match wanted.and_then(|i| sim.profiles.get(i.parse::<usize>().ok()?)) {
            Some(p) => fine(&format!(
                "<t:MediaUri><t:Uri>rtsp://{WRONG_HOST}:{}{}</t:Uri></t:MediaUri>",
                sim.rtsp_port, p.path
            )),
            None => fault("NoProfile", "No such profile"),
        }
    } else {
        fault("ActionNotSupported", "Action Not Implemented")
    }
}

/// The digest is right, and the time is that of the camera, more or less.
fn message_login(sim: &Sim, body: &str, now: i64) -> bool {
    let good = (|| {
        let created = inside(body, "Created")?;
        let mut hash = Sha1::new();
        hash.update(STANDARD.decode(inside(body, "Nonce")?).ok()?);
        hash.update(created);
        hash.update(&sim.password);
        let near = (seconds(created)? - now).abs() < 10;
        let right = inside(body, "Password")? == STANDARD.encode(hash.finalize());
        Some(near && right && inside(body, "Username")? == "admin")
    })();
    if good == Some(false) {
        sim.refuse();
    }
    good == Some(true)
}

/// The text of an element with no prefix.
fn inside<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    xml.split('<').find_map(|part| {
        let (tag, text) = part.split_once('>')?;
        // Not one whose name only starts the same.
        (tag.split(' ').next() == Some(name)).then_some(text)
    })
}

fn now() -> i64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |t| t.as_secs() as i64)
}

/// The day after so many since 1970.
fn date(days: i64) -> (i64, i64, i64) {
    let mut left = days;
    let mut year = 1970;
    loop {
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let february = if leap { 29 } else { 28 };
        for (month, length) in (1..).zip([31, february, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31]) {
            if left < length {
                return (year, month, left + 1);
            }
            left -= length;
        }
        year += 1;
    }
}

/// Of a `2026-12-23T10:20:30.123Z`.
fn seconds(text: &str) -> Option<i64> {
    let (day, time) = text.split_once('T')?;
    let day = (0..60_000).find(|d| {
        let (y, m, d) = date(*d);
        format!("{y:04}-{m:02}-{d:02}") == day
    })?;
    let mut parts = time.split([':', '.', 'Z']).map(|p| p.parse::<i64>().ok());
    Some(day * 86400 + parts.next()?? * 3600 + parts.next()?? * 60 + parts.next()??)
}

pub async fn serve_rtsp(sim: Sim, listener: TcpListener) -> Result<()> {
    loop {
        let (tcp, _) = listener.accept().await?;
        let sim = sim.clone();
        tokio::spawn(async move {
            let _ = rtsp(sim, tcp).await;
        });
    }
}

async fn rtsp(sim: Sim, mut tcp: TcpStream) -> io::Result<()> {
    while let Some(request) = read(&mut tcp).await? {
        let Some(cseq) = request.exact("CSeq") else {
            tcp.write_all(b"RTSP/1.0 400 Bad Request\r\nServer: rtsp_demo\r\n\r\n").await?;
            continue;
        };
        let answer = |status: &str, headers: &str, body: &str| {
            format!("RTSP/1.0 {status}\r\nServer: rtsp_demo\r\nCseq: {cseq}\r\n{headers}\r\n{body}")
        };
        if request.login(&sim) != Some(true) {
            let headers = format!("Www-Authenticate: {}\r\n", challenge());
            tcp.write_all(answer("401 Unauthorized", &headers, "").as_bytes()).await?;
            continue;
        }
        let session = format!("Session: {SESSION}\r\n");
        let path = request.uri.splitn(4, '/').nth(3).unwrap_or_default();
        let known = sim.profiles.iter().any(|p| format!("/{path}").starts_with(p.path));
        let reply = match request.method.as_str() {
            _ if !known => answer("404 Not Found", "", ""),
            "DESCRIBE" => {
                let uri = &request.uri;
                let sdp = format!(
                    "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=pps_rtsp\r\nt=0 0\r\n\
                     a=control:{uri}\r\na=range:npt=0-\r\n\
                     m=video 0 RTP/AVP 96\r\nc=IN IP4 0.0.0.0\r\na=rtpmap:96 H264/90000\r\n\
                     a=control:{uri}/track1\r\n\
                     m=audio 0 RTP/AVP 97\r\nc=IN IP4 0.0.0.0\r\na=rtpmap:97 PCMU/8000/1\r\n\
                     a=control:{uri}/track2\r\n"
                );
                let headers =
                    format!("Content-Type: application/sdp\r\nContent-Length: {}\r\n", sdp.len());
                answer("200 OK", &headers, &sdp)
            }
            "SETUP" => {
                let channels = if path.ends_with("track2") { "2-3" } else { "0-1" };
                let transport =
                    format!("Transport: RTP/AVP/TCP;ssrc=22345682;interleaved={channels}\r\n");
                answer("200 OK", &format!("{session}{transport}"), "")
            }
            _ => answer("200 OK", &session, ""),
        };
        tcp.write_all(reply.as_bytes()).await?;
        if request.method == "PLAY" && known {
            sim.stats.plays.fetch_add(1, Ordering::Relaxed);
            return play(&sim.clip, tcp).await;
        }
    }
    Ok(())
}

async fn play(clip: &Clip, tcp: TcpStream) -> io::Result<()> {
    let (mut requests, mut out) = tcp.into_split();
    // What comes meanwhile only keeps the session alive.
    let drain = tokio::spawn(async move { while let Ok(Some(_)) = read(&mut requests).await {} });
    let fps = clip.fps.max(1);
    let mut every = tokio::time::interval(Duration::from_secs(1) / fps);
    let (mut video, mut audio) = (0u16, 0u16);
    for (count, frame) in clip.frames.iter().cycle().enumerate() {
        every.tick().await;
        if drain.is_finished() {
            break;
        }
        let time = (count as u32).wrapping_mul(90_000 / fps);
        for (payload, last) in packets(frame) {
            out.write_all(&rtp(0, 96, last, video, time, &payload)).await?;
            video = video.wrapping_add(1);
        }
        let silence = vec![0xFF; 8000 / fps as usize];
        let time = (count as u32).wrapping_mul(8000 / fps);
        out.write_all(&rtp(2, 97, true, audio, time, &silence)).await?;
        audio = audio.wrapping_add(1);
    }
    drain.abort();
    Ok(())
}

/// The RTP payloads of a frame, and whether each is the last.
fn packets(frame: &[u8]) -> Vec<(Vec<u8>, bool)> {
    let mut at: Vec<_> = (0..frame.len()).filter(|i| frame[*i..].starts_with(&[0, 0, 1])).collect();
    at.push(frame.len() + 1);
    let mut packets = vec![];
    for w in at.windows(2) {
        // The zero before the next start code may be part of it.
        let unit = &frame[w[0] + 3..(w[1] - 1).min(frame.len())];
        if unit.len() <= MAX_RTP {
            packets.push((unit.to_vec(), false));
            continue;
        }
        let parts = unit[1..].chunks(MAX_RTP);
        let end = parts.len() - 1;
        for (i, part) in parts.enumerate() {
            let edge = if i == 0 { 0x80 } else { 0 } | if i == end { 0x40 } else { 0 };
            let mut payload = vec![unit[0] & 0xE0 | 28, edge | unit[0] & 0x1F];
            payload.extend_from_slice(part);
            packets.push((payload, false));
        }
    }
    if let Some(last) = packets.last_mut() {
        last.1 = true;
    }
    packets
}

fn rtp(channel: u8, kind: u8, last: bool, count: u16, time: u32, payload: &[u8]) -> Vec<u8> {
    let mut packet = vec![b'$', channel];
    packet.extend((payload.len() as u16 + 12).to_be_bytes());
    packet.extend([0x80, kind | if last { 0x80 } else { 0 }]);
    packet.extend(count.to_be_bytes());
    packet.extend(time.to_be_bytes());
    packet.extend([0, 0, 0, channel]);
    packet.extend_from_slice(payload);
    packet
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_come_and_go() {
        assert_eq!(date(0), (1970, 1, 1));
        assert_eq!(date(19_782), (2024, 2, 29));
        assert_eq!(seconds("2024-02-29T01:02:03.999Z"), Some(19_782 * 86400 + 3723));
    }
}
