//! RTSP live media over TCP interleaved transport: DESCRIBE/SETUP/PLAY, SDP, RTP
//! depacketizers for H.264/H.265 and G.711 audio.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::time::Duration;

use base64::Engine as _;
use bytes::Bytes;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout};

use crate::auth::{AuthState, Credentials, Tries};
use crate::{Error, Result};

pub const DEFAULT_PORT: u16 = 554;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const REPLY_TIMEOUT: Duration = Duration::from_secs(15);
const MEDIA_TIMEOUT: Duration = Duration::from_secs(12);
const MAX_HEAD: usize = 64 * 1024;
const MAX_INTERLEAVED: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioCodec {
    PcmAlaw,
    PcmMulaw,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Packet {
    Video { codec: VideoCodec, keyframe: bool, data: Bytes },
    Audio { codec: AudioCodec, sample_rate: u32, data: Bytes },
}

pub fn url(host: &str, port: u16, path_query: &str) -> String {
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    let path =
        if path_query.starts_with('/') { path_query.to_owned() } else { format!("/{path_query}") };
    format!("rtsp://{host}:{port}{path}")
}

/// Connects, describes and starts a live session for one channel.
pub async fn connect(
    host: &str,
    port: u16,
    path_query: &str,
    credentials: Credentials,
) -> Result<RtspSession> {
    let base_url = url(host, port, path_query);
    let address = (host, port);
    let tcp = timeout(CONNECT_TIMEOUT, TcpStream::connect(address))
        .await
        .map_err(|_| Error::Timeout("connecting to RTSP"))??;
    tcp.set_nodelay(true)?;
    let mut session = RtspSession {
        conn: Conn { tcp, buf: Vec::new() },
        base_url,
        credentials,
        auth: AuthState::default(),
        authenticated: false,
        cseq: 0,
        session_id: None,
        keepalive_after: Duration::from_secs(30),
        next_keepalive: Instant::now(),
        video: None,
        audio: None,
        ready: VecDeque::new(),
        pending: VecDeque::new(),
    };

    let describe = session
        .send_request("DESCRIBE", &session.base_url.clone(), &[("Accept", "application/sdp")], None)
        .await?;
    let sdp_text = String::from_utf8_lossy(&describe.body);
    let sdp = parse_sdp(&sdp_text)?;
    let base = session.base_url.clone();

    let video_setup = setup_track(&mut session, &base, &sdp.video.control, (0, 1)).await?;
    session.take_session_header(&video_setup)?;
    let video_channels = parse_interleaved(video_setup.header("transport")).unwrap_or((0, 1));
    session.video = Some(VideoTrack {
        depacketizer: match sdp.video.codec {
            VideoCodec::H264 => Depacketizer::H264(H264Depacketizer::new(&sdp.video.params)),
            VideoCodec::H265 => Depacketizer::H265(H265Depacketizer::new(&sdp.video.params)),
        },
        channel: video_channels.0,
    });

    if let Some(audio) = &sdp.audio {
        match setup_track(&mut session, &base, &audio.control, (2, 3)).await {
            Ok(reply) => {
                session.take_session_header(&reply)?;
                let channels = parse_interleaved(reply.header("transport")).unwrap_or((2, 3));
                session.audio = Some(AudioTrack {
                    depacketizer: AudioDepacketizer {
                        codec: audio.codec,
                        sample_rate: audio.sample_rate,
                    },
                    channel: channels.0,
                });
            }
            Err(Error::Auth) => return Err(Error::Auth),
            Err(e) => log::warn!("RTSP audio track unavailable: {e}"),
        }
    }

    let play_url = session.base_url.clone();
    session.send_request("PLAY", &play_url, &[("Range", "npt=0.000-")], None).await?;
    let interval = session.keepalive_after.clamp(Duration::from_secs(5), Duration::from_secs(30));
    session.next_keepalive = Instant::now() + interval;
    Ok(session)
}

struct VideoTrack {
    depacketizer: Depacketizer,
    channel: u8,
}

struct AudioTrack {
    depacketizer: AudioDepacketizer,
    channel: u8,
}

pub struct RtspSession {
    conn: Conn,
    base_url: String,
    credentials: Credentials,
    auth: AuthState,
    authenticated: bool,
    cseq: u32,
    session_id: Option<String>,
    keepalive_after: Duration,
    next_keepalive: Instant,
    video: Option<VideoTrack>,
    audio: Option<AudioTrack>,
    ready: VecDeque<Packet>,
    pending: VecDeque<Incoming>,
}

impl RtspSession {
    /// `None` when the device ended the stream. Not cancel-safe.
    pub async fn next_packet(&mut self) -> Result<Option<Packet>> {
        loop {
            if let Some(packet) = self.ready.pop_front() {
                return Ok(Some(packet));
            }
            if let Some(pending) = self.pending.pop_front() {
                self.process_incoming(pending)?;
                continue;
            }
            if Instant::now() >= self.next_keepalive {
                if let Err(e) = self.send_keepalive().await {
                    log::debug!("RTSP keepalive failed: {e}");
                    return Err(e);
                }
                let interval =
                    self.keepalive_after.clamp(Duration::from_secs(5), Duration::from_secs(30));
                self.next_keepalive = Instant::now() + interval;
            }
            let incoming = match timeout(MEDIA_TIMEOUT, self.conn.read_message()).await {
                Err(_) => return Err(Error::Timeout("no media from device")),
                Ok(reply) => reply?,
            };
            let Some(incoming) = incoming else { return Ok(None) };
            match incoming {
                Incoming::Message(message) if !message.is_response() => {
                    self.answer_server_request(&message).await?;
                }
                Incoming::Message(_) => {
                    // Responses to keepalives, or late replies, carry nothing useful.
                }
                other => self.process_incoming(other)?,
            }
        }
    }

    fn process_incoming(&mut self, incoming: Incoming) -> Result<()> {
        let Incoming::Interleaved { channel, data } = incoming else { return Ok(()) };
        if let Some(track) = &mut self.video
            && track.channel == channel
        {
            let packets = track.depacketizer.push(&data)?;
            self.ready.extend(packets);
            return Ok(());
        }
        if let Some(track) = &mut self.audio
            && track.channel == channel
        {
            let packet = track.depacketizer.push(&data);
            if let Some(packet) = packet {
                self.ready.push_back(packet);
            }
        }
        Ok(())
    }

    fn next_cseq(&mut self) -> u32 {
        self.cseq = self.cseq.wrapping_add(1);
        if self.cseq == 0 {
            self.cseq = 1;
        }
        self.cseq
    }

    async fn send_request(
        &mut self,
        method: &str,
        uri: &str,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<RtspMessage> {
        let mut tries = Tries::default();
        'retry: loop {
            let cseq = self.next_cseq();
            let authorization = self.auth.header(&self.credentials, method, uri)?;
            let sent = authorization.is_some();
            let mut request =
                format!("{method} {uri} RTSP/1.0\r\nCSeq: {cseq}\r\nUser-Agent: Caracal\r\n");
            if let Some(session) = &self.session_id {
                request.push_str(&format!("Session: {session}\r\n"));
            }
            if let Some(auth) = authorization {
                request.push_str(&format!("Authorization: {auth}\r\n"));
            }
            for (key, value) in headers {
                request.push_str(&format!("{key}: {value}\r\n"));
            }
            if let Some(body) = body {
                request.push_str(&format!("Content-Length: {}\r\n", body.len()));
            }
            request.push_str("\r\n");
            timeout(REPLY_TIMEOUT, self.conn.tcp.write_all(request.as_bytes()))
                .await
                .map_err(|_| Error::Timeout("sending RTSP request"))??;
            if let Some(body) = body {
                timeout(REPLY_TIMEOUT, self.conn.tcp.write_all(body))
                    .await
                    .map_err(|_| Error::Timeout("sending RTSP body"))??;
            }
            loop {
                let incoming = match timeout(REPLY_TIMEOUT, self.conn.read_message()).await {
                    Err(_) => return Err(Error::Timeout("no RTSP reply from device")),
                    Ok(reply) => reply?,
                };
                let Some(incoming) = incoming else {
                    return Err(Error::Io(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "RTSP connection closed",
                    )));
                };
                match incoming {
                    Incoming::Interleaved { channel, data } => {
                        self.pending.push_back(Incoming::Interleaved { channel, data });
                    }
                    Incoming::Message(message) if !message.is_response() => {
                        self.answer_server_request(&message).await?;
                    }
                    Incoming::Message(message) => {
                        if message.cseq() != Some(cseq) {
                            log::debug!("ignoring RTSP reply for another CSeq");
                            continue;
                        }
                        match message.status {
                            Some(401) => {
                                let challenges: Vec<&str> = message
                                    .headers
                                    .iter()
                                    .filter(|(k, _)| k.eq_ignore_ascii_case("www-authenticate"))
                                    .map(|(_, v)| v.as_str())
                                    .collect();
                                self.auth.retry(&mut tries, sent, challenges)?;
                                continue 'retry;
                            }
                            Some(403) => {
                                return Err(if self.authenticated {
                                    Error::Forbidden
                                } else {
                                    Error::Auth
                                });
                            }
                            Some(code) if !(200..300).contains(&code) => {
                                let body: String = message
                                    .body
                                    .iter()
                                    .map(|b| *b as char)
                                    .filter(|c| !c.is_control())
                                    .take(256)
                                    .collect();
                                return Err(Error::Status { code, body });
                            }
                            Some(_) => {
                                self.authenticated = true;
                                return Ok(message);
                            }
                            None => {
                                return Err(Error::Protocol("RTSP reply without status".into()));
                            }
                        }
                    }
                }
            }
        }
    }

    fn take_session_header(&mut self, reply: &RtspMessage) -> Result<()> {
        let header = reply
            .header("session")
            .ok_or_else(|| Error::Protocol("RTSP reply without Session".into()))?;
        let mut parts = header.split(';');
        let id = parts.next().unwrap_or_default().trim();
        if id.is_empty() {
            return Err(Error::Protocol("empty RTSP Session id".into()));
        }
        self.session_id = Some(id.to_owned());
        for part in parts {
            let part = part.trim();
            if let Some(value) = part.strip_prefix("timeout=")
                && let Ok(seconds) = value.trim().parse::<u64>()
                && seconds > 0
            {
                // Keepalive around half the device's deadline.
                self.keepalive_after = Duration::from_secs((seconds / 2).max(1));
            }
        }
        Ok(())
    }

    async fn answer_server_request(&mut self, message: &RtspMessage) -> Result<()> {
        let cseq = message.cseq().unwrap_or_default();
        let mut reply = format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\n");
        if let Some(session) = &self.session_id {
            reply.push_str(&format!("Session: {session}\r\n"));
        }
        reply.push_str("\r\n");
        timeout(REPLY_TIMEOUT, self.conn.tcp.write_all(reply.as_bytes()))
            .await
            .map_err(|_| Error::Timeout("replying to RTSP server"))??;
        Ok(())
    }

    async fn send_keepalive(&mut self) -> Result<()> {
        let cseq = self.next_cseq();
        let uri = self.base_url.clone();
        let auth = self.auth.header(&self.credentials, "OPTIONS", &uri)?;
        let mut request = format!("OPTIONS {uri} RTSP/1.0\r\nCSeq: {cseq}\r\n");
        if let Some(session) = &self.session_id {
            request.push_str(&format!("Session: {session}\r\n"));
        }
        if let Some(auth) = auth {
            request.push_str(&format!("Authorization: {auth}\r\n"));
        }
        request.push_str("\r\n");
        timeout(REPLY_TIMEOUT, self.conn.tcp.write_all(request.as_bytes()))
            .await
            .map_err(|_| Error::Timeout("sending RTSP keepalive"))??;
        Ok(())
    }
}

struct Conn {
    tcp: TcpStream,
    buf: Vec<u8>,
}

impl Conn {
    async fn fill(&mut self) -> Result<bool> {
        let mut chunk = [0u8; 8192];
        let n = self.tcp.read(&mut chunk).await?;
        if n == 0 {
            return Ok(false);
        }
        self.buf.extend_from_slice(&chunk[..n]);
        if self.buf.len() > MAX_INTERLEAVED {
            return Err(Error::Protocol("RTSP stream buffer too large".into()));
        }
        Ok(true)
    }

    async fn ensure(&mut self, len: usize) -> Result<bool> {
        while self.buf.len() < len {
            if !self.fill().await? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn read_line(&mut self, max: usize) -> Result<Option<String>> {
        loop {
            if let Some(pos) = self.buf.windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&self.buf[..pos]).into_owned();
                self.buf.drain(..pos + 2);
                return Ok(Some(line));
            }
            if self.buf.len() > max {
                return Err(Error::Protocol("RTSP line too long".into()));
            }
            if !self.fill().await? {
                if self.buf.is_empty() {
                    return Ok(None);
                }
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "RTSP connection closed mid-line",
                )));
            }
        }
    }

    async fn read_message(&mut self) -> Result<Option<Incoming>> {
        if !self.ensure(1).await? {
            return Ok(None);
        }
        if self.buf[0] == b'$' {
            if !self.ensure(4).await? {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short interleaved frame",
                )));
            }
            let channel = self.buf[1];
            let len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
            if len > MAX_INTERLEAVED {
                return Err(Error::Protocol("interleaved frame too large".into()));
            }
            if !self.ensure(4 + len).await? {
                return Err(Error::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short interleaved frame body",
                )));
            }
            let data = self.buf[4..4 + len].to_vec();
            self.buf.drain(..4 + len);
            return Ok(Some(Incoming::Interleaved { channel, data }));
        }
        let Some(start_line) = self.read_line(MAX_HEAD).await? else { return Ok(None) };
        let mut headers = Vec::new();
        loop {
            let Some(line) = self.read_line(MAX_HEAD).await? else { return Ok(None) };
            if line.is_empty() {
                break;
            }
            if let Some((key, value)) = line.split_once(':') {
                headers.push((key.trim().to_owned(), value.trim().to_owned()));
            }
        }
        let content_length = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
            .and_then(|(_, v)| v.trim().parse::<usize>().ok())
            .unwrap_or(0);
        if content_length > MAX_INTERLEAVED {
            return Err(Error::Protocol("RTSP message body too large".into()));
        }
        if !self.ensure(content_length).await? {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "short RTSP message body",
            )));
        }
        let body = self.buf[..content_length].to_vec();
        self.buf.drain(..content_length);
        let is_response = start_line.starts_with("RTSP/");
        let status = if is_response {
            start_line.split_whitespace().nth(1).and_then(|s| s.parse().ok())
        } else {
            None
        };
        Ok(Some(Incoming::Message(RtspMessage { status, headers, body })))
    }
}

enum Incoming {
    Interleaved { channel: u8, data: Vec<u8> },
    Message(RtspMessage),
}

struct RtspMessage {
    status: Option<u16>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RtspMessage {
    fn is_response(&self) -> bool {
        self.status.is_some()
    }

    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    fn cseq(&self) -> Option<u32> {
        self.header("cseq").and_then(|v| v.trim().parse().ok())
    }
}

fn parse_interleaved(transport: Option<&str>) -> Option<(u8, u8)> {
    let transport = transport?;
    for part in transport.split(';') {
        let part = part.trim();
        if let Some((key, value)) = part.split_once('=')
            && key.trim().eq_ignore_ascii_case("interleaved")
        {
            let (a, b) = value.trim().split_once('-')?;
            return Some((a.trim().parse().ok()?, b.trim().parse().ok()?));
        }
    }
    None
}

fn resolve_control(base: &str, control: &str) -> String {
    let control = control.trim();
    if control.is_empty() || control == "*" {
        return base.to_owned();
    }
    if control.starts_with("rtsp://") || control.starts_with("rtsps://") {
        return control.to_owned();
    }
    if let Some(rest) = control.strip_prefix('/') {
        let origin = match base.find("://") {
            Some(scheme) => match base[scheme + 3..].find('/') {
                Some(slash) => &base[..scheme + 3 + slash],
                None => base,
            },
            None => "",
        };
        return format!("{origin}/{rest}");
    }
    format!("{}/{}", base.trim_end_matches('/'), control.trim_start_matches('/'))
}

/// Firmware differs on where a relative control goes when the base URL has a query:
/// after it (`...?x=1/trackID=0`) or as a path segment before it
/// (`.../trackID=0?x=1`). Try the first form, then the other on a 4xx.
fn control_candidates(base: &str, control: &str) -> Vec<String> {
    let control = control.trim();
    let mut out = vec![resolve_control(base, control)];
    if !control.is_empty()
        && control != "*"
        && !control.starts_with("rtsp://")
        && !control.starts_with("rtsps://")
        && !control.starts_with('/')
        && let Some((path, query)) = base.split_once('?')
    {
        let alternative =
            format!("{}/{}?{query}", path.trim_end_matches('/'), control.trim_start_matches('/'));
        if !out.contains(&alternative) {
            out.push(alternative);
        }
    }
    out
}

async fn setup_track(
    session: &mut RtspSession,
    base: &str,
    control: &str,
    channels: (u8, u8),
) -> Result<RtspMessage> {
    let transport = format!("RTP/AVP/TCP;unicast;interleaved={}-{}", channels.0, channels.1);
    let candidates = control_candidates(base, control);
    let mut last = None;
    for (index, url) in candidates.iter().enumerate() {
        match session.send_request("SETUP", url, &[("Transport", transport.as_str())], None).await {
            Ok(reply) => return Ok(reply),
            Err(e @ Error::Status { code: 400 | 404 | 415, .. })
                if index + 1 < candidates.len() =>
            {
                log::debug!("RTSP SETUP failed for {url}: {e}; trying another control URL");
                last = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| Error::Protocol("no RTSP SETUP URL".into())))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ParameterSets {
    pub vps: Option<Vec<u8>>,
    pub sps: Option<Vec<u8>>,
    pub pps: Option<Vec<u8>>,
}

pub struct VideoTrackInfo {
    pub control: String,
    pub codec: VideoCodec,
    pub payload_type: u8,
    pub params: ParameterSets,
}

pub struct AudioTrackInfo {
    pub control: String,
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub payload_type: u8,
}

pub struct Sdp {
    pub video: VideoTrackInfo,
    pub audio: Option<AudioTrackInfo>,
}

#[derive(Default)]
struct Media {
    kind: String,
    formats: Vec<u8>,
    rtpmap: HashMap<u8, (String, u32)>,
    fmtp: HashMap<u8, String>,
    control: Option<String>,
}

pub fn parse_sdp(text: &str) -> Result<Sdp> {
    let mut session_control: Option<String> = None;
    let mut medias: Vec<Media> = Vec::new();
    let mut current: Option<Media> = None;
    for raw in text.lines() {
        let line = raw.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("m=") {
            if let Some(media) = current.take() {
                medias.push(media);
            }
            let mut parts = rest.split_whitespace();
            let kind = parts.next().unwrap_or_default().to_ascii_lowercase();
            let _port = parts.next();
            let _proto = parts.next();
            let formats = parts.filter_map(|p| p.parse::<u8>().ok()).collect();
            current = Some(Media { kind, formats, ..Default::default() });
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            if let Some(media) = current.as_mut()
                && let Some((pt, rest)) = rest.split_once(' ')
            {
                let mut enc = rest.split('/');
                if let Ok(pt) = pt.trim().parse::<u8>() {
                    let name = enc.next().unwrap_or_default().trim().to_ascii_uppercase();
                    let rate = enc.next().and_then(|v| v.trim().parse().ok()).unwrap_or(90000);
                    media.rtpmap.insert(pt, (name, rate));
                }
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=fmtp:") {
            if let Some(media) = current.as_mut()
                && let Some((pt, rest)) = rest.split_once(' ')
                && let Ok(pt) = pt.trim().parse::<u8>()
            {
                media.fmtp.insert(pt, rest.trim().to_owned());
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("a=control:") {
            let value = rest.trim().to_owned();
            if let Some(media) = current.as_mut() {
                media.control = Some(value);
            } else {
                session_control = Some(value);
            }
        }
    }
    if let Some(media) = current {
        medias.push(media);
    }

    let video = medias
        .iter()
        .filter(|m| m.kind == "video")
        .find_map(|m| {
            m.formats.iter().copied().find_map(|pt| {
                let (encoding, _) = m.rtpmap.get(&pt)?;
                let codec = match encoding.as_str() {
                    "H264" => VideoCodec::H264,
                    "H265" | "HEVC" => VideoCodec::H265,
                    _ => return None,
                };
                let params =
                    m.fmtp.get(&pt).map(|f| parse_param_sets(codec, f)).unwrap_or_default();
                Some(VideoTrackInfo {
                    control: m.control.clone().or(session_control.clone()).unwrap_or_default(),
                    codec,
                    payload_type: pt,
                    params,
                })
            })
        })
        .ok_or(Error::Unsupported)?;

    let audio = medias.iter().filter(|m| m.kind == "audio").find_map(|m| {
        m.formats.iter().copied().find_map(|pt| {
            let (encoding, rate) = match m.rtpmap.get(&pt) {
                Some((enc, rate)) => (enc.as_str(), *rate),
                None if pt == 0 => ("PCMU", 8000),
                None if pt == 8 => ("PCMA", 8000),
                None => return None,
            };
            let codec = match encoding {
                "PCMU" | "ULAW" | "G711U" => AudioCodec::PcmMulaw,
                "PCMA" | "ALAW" | "G711A" => AudioCodec::PcmAlaw,
                _ => return None,
            };
            Some(AudioTrackInfo {
                control: m.control.clone().or(session_control.clone()).unwrap_or_default(),
                codec,
                sample_rate: rate.max(8000),
                payload_type: pt,
            })
        })
    });

    Ok(Sdp { video, audio })
}

fn parse_param_sets(codec: VideoCodec, fmtp: &str) -> ParameterSets {
    let mut sets = ParameterSets::default();
    for field in fmtp.split(';') {
        let Some((key, value)) = field.split_once('=') else { continue };
        let key = key.trim().to_ascii_lowercase();
        let value = value.trim();
        match (codec, key.as_str()) {
            (VideoCodec::H264, "sprop-parameter-sets") => {
                for part in value.split(',') {
                    if let Some(nal) = decode_base64(part.trim()) {
                        match nal.first().copied().map(|b| b & 0x1f) {
                            Some(7) => sets.sps = Some(nal),
                            Some(8) => sets.pps = Some(nal),
                            _ => {}
                        }
                    }
                }
            }
            (VideoCodec::H265, "sprop-vps") => {
                sets.vps = value.split(',').find_map(|p| decode_base64(p.trim()));
            }
            (VideoCodec::H265, "sprop-sps") => {
                sets.sps = value.split(',').find_map(|p| decode_base64(p.trim()));
            }
            (VideoCodec::H265, "sprop-pps") => {
                sets.pps = value.split(',').find_map(|p| decode_base64(p.trim()));
            }
            _ => {}
        }
    }
    sets
}

fn decode_base64(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    base64::engine::general_purpose::STANDARD
        .decode(text)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(text))
        .ok()
}

// --- RTP depacketization ----------------------------------------------------

struct Rtp<'a> {
    marker: bool,
    _payload_type: u8,
    seq: u16,
    timestamp: u32,
    payload: &'a [u8],
}

fn parse_rtp(packet: &[u8]) -> Option<Rtp<'_>> {
    if packet.len() < 12 || packet[0] >> 6 != 2 {
        return None;
    }
    let csrc = usize::from(packet[0] & 0x0f) * 4;
    let mut offset = 12 + csrc;
    if packet[0] & 0x10 != 0 {
        if offset + 4 > packet.len() {
            return None;
        }
        let words = u16::from_be_bytes([packet[offset + 2], packet[offset + 3]]) as usize;
        offset += 4 + words * 4;
    }
    if offset > packet.len() {
        return None;
    }
    let marker = packet[1] & 0x80 != 0;
    let payload_type = packet[1] & 0x7f;
    let seq = u16::from_be_bytes([packet[2], packet[3]]);
    let timestamp = u32::from_be_bytes([packet[4], packet[5], packet[6], packet[7]]);
    let mut end = packet.len();
    if packet[0] & 0x20 != 0 {
        let padding = *packet.last()? as usize;
        if padding == 0 || padding > end - offset {
            return None;
        }
        end -= padding;
    }
    Some(Rtp { marker, _payload_type: payload_type, seq, timestamp, payload: &packet[offset..end] })
}

fn start_code(out: &mut Vec<u8>) {
    out.extend_from_slice(&[0, 0, 0, 1]);
}

#[derive(Default)]
struct AccessUnit {
    nals: Vec<Vec<u8>>,
    keyframe: bool,
    has_vps: bool,
    has_sps: bool,
    has_pps: bool,
}

impl AccessUnit {
    fn clear(&mut self) {
        self.nals.clear();
        self.keyframe = false;
        self.has_vps = false;
        self.has_sps = false;
        self.has_pps = false;
    }

    fn add_h264(&mut self, nal: Vec<u8>) {
        if let Some(first) = nal.first().copied() {
            match first & 0x1f {
                5 => self.keyframe = true,
                7 => self.has_sps = true,
                8 => self.has_pps = true,
                _ => {}
            }
        }
        self.nals.push(nal);
    }

    fn add_h265(&mut self, nal: Vec<u8>) {
        if nal.len() >= 2 {
            match (nal[0] >> 1) & 0x3f {
                16..=21 => self.keyframe = true,
                32 => self.has_vps = true,
                33 => self.has_sps = true,
                34 => self.has_pps = true,
                _ => {}
            }
        }
        self.nals.push(nal);
    }

    fn finish_h264(&mut self, params: &ParameterSets) -> Option<Packet> {
        if self.nals.is_empty() {
            self.clear();
            return None;
        }
        let keyframe = self.keyframe;
        let mut out = Vec::new();
        if keyframe {
            if !self.has_sps
                && let Some(sps) = &params.sps
            {
                start_code(&mut out);
                out.extend_from_slice(sps);
            }
            if !self.has_pps
                && let Some(pps) = &params.pps
            {
                start_code(&mut out);
                out.extend_from_slice(pps);
            }
        }
        for nal in self.nals.drain(..) {
            start_code(&mut out);
            out.extend_from_slice(&nal);
        }
        self.clear();
        Some(Packet::Video { codec: VideoCodec::H264, keyframe, data: Bytes::from(out) })
    }

    fn finish_h265(&mut self, params: &ParameterSets) -> Option<Packet> {
        if self.nals.is_empty() {
            self.clear();
            return None;
        }
        let keyframe = self.keyframe;
        let mut out = Vec::new();
        if keyframe {
            for (has, set) in [
                (self.has_vps, params.vps.as_ref()),
                (self.has_sps, params.sps.as_ref()),
                (self.has_pps, params.pps.as_ref()),
            ] {
                if !has && let Some(set) = set {
                    start_code(&mut out);
                    out.extend_from_slice(set);
                }
            }
        }
        for nal in self.nals.drain(..) {
            start_code(&mut out);
            out.extend_from_slice(&nal);
        }
        self.clear();
        Some(Packet::Video { codec: VideoCodec::H265, keyframe, data: Bytes::from(out) })
    }
}

enum Depacketizer {
    H264(H264Depacketizer),
    H265(H265Depacketizer),
}

impl Depacketizer {
    fn push(&mut self, rtp_packet: &[u8]) -> Result<Vec<Packet>> {
        let Some(rtp) = parse_rtp(rtp_packet) else {
            return Ok(Vec::new());
        };
        match self {
            Self::H264(d) => Ok(d.push(&rtp)),
            Self::H265(d) => Ok(d.push(&rtp)),
        }
    }
}

struct H264Depacketizer {
    params: ParameterSets,
    au: AccessUnit,
    current_ts: Option<u32>,
    last_seq: Option<u16>,
    fu: Option<(u8, Vec<u8>)>,
    drop_until_key: bool,
}

impl H264Depacketizer {
    fn new(params: &ParameterSets) -> Self {
        Self {
            params: params.clone(),
            au: AccessUnit::default(),
            current_ts: None,
            last_seq: None,
            fu: None,
            drop_until_key: false,
        }
    }

    fn on_loss(&mut self) {
        self.au.clear();
        self.fu = None;
        self.current_ts = None;
        self.drop_until_key = true;
    }

    fn add_nal(&mut self, nal: Vec<u8>) {
        match nal.first().copied().map(|b| b & 0x1f) {
            Some(7) => self.params.sps = Some(nal.clone()),
            Some(8) => self.params.pps = Some(nal.clone()),
            _ => {}
        }
        self.au.add_h264(nal);
    }

    fn push(&mut self, rtp: &Rtp<'_>) -> Vec<Packet> {
        let mut out = Vec::new();
        if let Some(last) = self.last_seq
            && last.wrapping_add(1) != rtp.seq
        {
            self.on_loss();
        }
        self.last_seq = Some(rtp.seq);
        if self.current_ts.is_some_and(|ts| ts != rtp.timestamp) {
            if let Some(packet) = self.au.finish_h264(&self.params) {
                out.push(packet);
            }
            self.fu = None;
        }
        self.current_ts = Some(rtp.timestamp);
        let payload = rtp.payload;
        if payload.is_empty() {
            if rtp.marker
                && let Some(packet) = self.au.finish_h264(&self.params)
            {
                out.push(packet);
            }
            return out;
        }
        let nal_type = payload[0] & 0x1f;
        let is_key_start = match nal_type {
            5 => true,
            24 => {
                // STAP-A: look for an IDR inside.
                let mut i = 1;
                let mut key = false;
                while i + 2 <= payload.len() {
                    let len = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if i + len > payload.len() {
                        break;
                    }
                    if len > 0 && payload[i] & 0x1f == 5 {
                        key = true;
                    }
                    i += len;
                }
                key
            }
            28 => payload.len() >= 2 && (payload[1] & 0x80 != 0) && (payload[1] & 0x1f == 5),
            _ => false,
        };
        if self.drop_until_key {
            if is_key_start {
                self.drop_until_key = false;
            } else {
                if rtp.marker {
                    self.au.clear();
                }
                return out;
            }
        }
        match nal_type {
            1..=23 => {
                self.add_nal(payload.to_vec());
            }
            24 => {
                let mut i = 1;
                while i + 2 <= payload.len() {
                    let len = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if len == 0 || i + len > payload.len() {
                        log::debug!("malformed STAP-A");
                        break;
                    }
                    self.add_nal(payload[i..i + len].to_vec());
                    i += len;
                }
            }
            28 => {
                if payload.len() < 2 {
                    log::debug!("short FU-A");
                } else {
                    let fu_header = payload[1];
                    let start = fu_header & 0x80 != 0;
                    let end = fu_header & 0x40 != 0;
                    let inner_type = fu_header & 0x1f;
                    if start {
                        if self.fu.is_some() {
                            // A new FU before the previous ended means a loss.
                            self.au.clear();
                            self.drop_until_key = true;
                            if inner_type != 5 {
                                self.fu = None;
                                if rtp.marker {
                                    self.au.clear();
                                }
                                return out;
                            }
                            self.drop_until_key = false;
                        }
                        let header = (payload[0] & 0xe0) | inner_type;
                        let mut nal = Vec::with_capacity(1 + payload.len().saturating_sub(2));
                        nal.push(header);
                        if end {
                            nal.extend_from_slice(&payload[2..]);
                            self.fu = None;
                            self.add_nal(nal);
                        } else {
                            nal.extend_from_slice(&payload[2..]);
                            self.fu = Some((inner_type, nal));
                        }
                    } else if let Some((expected, mut nal)) = self.fu.take() {
                        if expected != inner_type {
                            self.on_loss();
                        } else {
                            nal.extend_from_slice(&payload[2..]);
                            if end {
                                self.add_nal(nal);
                            } else {
                                self.fu = Some((expected, nal));
                            }
                        }
                    }
                }
            }
            // STAP-B, MTAP and FU-B are not required for the common Dahua profile.
            25..=27 | 29 => {
                log::debug!("unsupported H.264 RTP packetization type {nal_type}");
                self.au.clear();
                self.drop_until_key = true;
            }
            _ => {}
        }
        if rtp.marker
            && let Some(packet) = self.au.finish_h264(&self.params)
        {
            out.push(packet);
        }
        out
    }
}

struct H265Depacketizer {
    params: ParameterSets,
    au: AccessUnit,
    current_ts: Option<u32>,
    last_seq: Option<u16>,
    fu: Option<(u8, Vec<u8>)>,
    drop_until_key: bool,
}

impl H265Depacketizer {
    fn new(params: &ParameterSets) -> Self {
        Self {
            params: params.clone(),
            au: AccessUnit::default(),
            current_ts: None,
            last_seq: None,
            fu: None,
            drop_until_key: false,
        }
    }

    fn on_loss(&mut self) {
        self.au.clear();
        self.fu = None;
        self.current_ts = None;
        self.drop_until_key = true;
    }

    fn add_nal(&mut self, nal: Vec<u8>) {
        if nal.len() >= 2 {
            match (nal[0] >> 1) & 0x3f {
                32 => self.params.vps = Some(nal.clone()),
                33 => self.params.sps = Some(nal.clone()),
                34 => self.params.pps = Some(nal.clone()),
                _ => {}
            }
        }
        self.au.add_h265(nal);
    }

    fn push(&mut self, rtp: &Rtp<'_>) -> Vec<Packet> {
        let mut out = Vec::new();
        if let Some(last) = self.last_seq
            && last.wrapping_add(1) != rtp.seq
        {
            self.on_loss();
        }
        self.last_seq = Some(rtp.seq);
        if self.current_ts.is_some_and(|ts| ts != rtp.timestamp) {
            if let Some(packet) = self.au.finish_h265(&self.params) {
                out.push(packet);
            }
            self.fu = None;
        }
        self.current_ts = Some(rtp.timestamp);
        let payload = rtp.payload;
        if payload.len() < 2 {
            if rtp.marker
                && let Some(packet) = self.au.finish_h265(&self.params)
            {
                out.push(packet);
            }
            return out;
        }
        let nal_type = (payload[0] >> 1) & 0x3f;
        let is_key_start = match nal_type {
            16..=21 => true,
            48 => {
                let mut i = 2;
                let mut key = false;
                while i + 2 <= payload.len() {
                    let len = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if i + len > payload.len() {
                        break;
                    }
                    if len >= 2 {
                        let ty = (payload[i] >> 1) & 0x3f;
                        if (16..=21).contains(&ty) {
                            key = true;
                        }
                    }
                    i += len;
                }
                key
            }
            49 => {
                payload.len() >= 3
                    && (payload[2] & 0x80 != 0)
                    && (16..=21).contains(&(payload[2] & 0x3f))
            }
            _ => false,
        };
        if self.drop_until_key {
            if is_key_start {
                self.drop_until_key = false;
            } else {
                if rtp.marker {
                    self.au.clear();
                }
                return out;
            }
        }
        match nal_type {
            0..=47 => self.add_nal(payload.to_vec()),
            48 => {
                let mut i = 2;
                while i + 2 <= payload.len() {
                    let len = u16::from_be_bytes([payload[i], payload[i + 1]]) as usize;
                    i += 2;
                    if len < 2 || i + len > payload.len() {
                        log::debug!("malformed HEVC aggregation packet");
                        break;
                    }
                    self.add_nal(payload[i..i + len].to_vec());
                    i += len;
                }
            }
            49 => {
                if payload.len() < 3 {
                    log::debug!("short FU");
                } else {
                    let fu_header = payload[2];
                    let start = fu_header & 0x80 != 0;
                    let end = fu_header & 0x40 != 0;
                    let inner_type = fu_header & 0x3f;
                    if start {
                        if self.fu.is_some() {
                            self.au.clear();
                            self.drop_until_key = true;
                            if !(16..=21).contains(&inner_type) {
                                self.fu = None;
                                if rtp.marker {
                                    self.au.clear();
                                }
                                return out;
                            }
                            self.drop_until_key = false;
                        }
                        let first = (payload[0] & 0x81) | (inner_type << 1);
                        let second = payload[1];
                        let mut nal = Vec::with_capacity(2 + payload.len().saturating_sub(3));
                        nal.push(first);
                        nal.push(second);
                        nal.extend_from_slice(&payload[3..]);
                        if end {
                            self.fu = None;
                            self.add_nal(nal);
                        } else {
                            self.fu = Some((inner_type, nal));
                        }
                    } else if let Some((expected, mut nal)) = self.fu.take() {
                        if expected != inner_type {
                            self.on_loss();
                        } else {
                            nal.extend_from_slice(&payload[3..]);
                            if end {
                                self.add_nal(nal);
                            } else {
                                self.fu = Some((expected, nal));
                            }
                        }
                    }
                }
            }
            _ => {}
        }
        if rtp.marker
            && let Some(packet) = self.au.finish_h265(&self.params)
        {
            out.push(packet);
        }
        out
    }
}

struct AudioDepacketizer {
    codec: AudioCodec,
    sample_rate: u32,
}

impl AudioDepacketizer {
    fn push(&mut self, rtp_packet: &[u8]) -> Option<Packet> {
        let rtp = parse_rtp(rtp_packet)?;
        if rtp.payload.is_empty() {
            return None;
        }
        Some(Packet::Audio {
            codec: self.codec,
            sample_rate: self.sample_rate,
            data: Bytes::copy_from_slice(rtp.payload),
        })
    }
}

/// A base64 SDP parameter set as Annex-B, for tests and callers.
pub fn annex_b(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len() + 4);
    start_code(&mut out);
    out.extend_from_slice(nal);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rtp(seq: u16, ts: u32, marker: bool, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![0x80, if marker { 0x80 } else { 0 } | 96];
        out.extend_from_slice(&seq.to_be_bytes());
        out.extend_from_slice(&ts.to_be_bytes());
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn parses_urls_and_controls() {
        assert_eq!(
            url("10.0.0.1", 554, "/cam/realmonitor?channel=1&subtype=0"),
            "rtsp://10.0.0.1:554/cam/realmonitor?channel=1&subtype=0"
        );
        assert_eq!(url("fe80::1", 8554, "cam"), "rtsp://[fe80::1]:8554/cam");
        assert_eq!(resolve_control("rtsp://h/cam?x=1", "trackID=0"), "rtsp://h/cam?x=1/trackID=0");
        assert_eq!(resolve_control("rtsp://h/cam?x=1", "/t/0"), "rtsp://h/t/0");
        assert_eq!(resolve_control("rtsp://h/cam", "rtsp://other/x"), "rtsp://other/x");
        assert_eq!(
            control_candidates("rtsp://h/cam?x=1", "trackID=0"),
            ["rtsp://h/cam?x=1/trackID=0", "rtsp://h/cam/trackID=0?x=1"]
        );
    }

    #[test]
    fn parses_h264_sdp_with_sprop() {
        let sdp = "v=0\r\no=- 0 0 IN IP4 0.0.0.0\r\ns=Media Server\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 packetization-mode=1; sprop-parameter-sets=Z0IAH5WoFAFuQA==,aM48gA==\r\n\
a=control:trackID=0\r\n\
m=audio 0 RTP/AVP 8\r\n\
a=rtpmap:8 PCMA/8000\r\n\
a=control:trackID=1\r\n";
        let parsed = parse_sdp(sdp).unwrap();
        assert_eq!(parsed.video.codec, VideoCodec::H264);
        assert_eq!(parsed.video.payload_type, 96);
        assert_eq!(parsed.video.control, "trackID=0");
        assert_eq!(parsed.video.params.sps.as_ref().unwrap()[0] & 0x1f, 7);
        assert_eq!(parsed.video.params.pps.as_ref().unwrap()[0] & 0x1f, 8);
        let audio = parsed.audio.unwrap();
        assert_eq!(audio.codec, AudioCodec::PcmAlaw);
        assert_eq!((audio.sample_rate, audio.control.as_str()), (8000, "trackID=1"));
    }

    #[test]
    fn parses_h265_sdp_and_static_audio() {
        let sdp = "m=video 0 RTP/AVP 98\n\
a=rtpmap:98 H265/90000\n\
a=fmtp:98 sprop-vps=QAEMAf//; sprop-sps=QgEBAWAAAQM=; sprop-pps=RAHA8vA=\n\
a=control:trackID=0\n\
m=audio 0 RTP/AVP 0\n\
a=control:trackID=1\n";
        let parsed = parse_sdp(sdp).unwrap();
        assert_eq!(parsed.video.codec, VideoCodec::H265);
        assert!(parsed.video.params.vps.is_some());
        assert!(parsed.video.params.sps.is_some());
        assert!(parsed.video.params.pps.is_some());
        assert_eq!(parsed.audio.unwrap().codec, AudioCodec::PcmMulaw);
    }

    #[test]
    fn rejects_sdp_without_supported_video() {
        let sdp = "m=video 0 RTP/AVP 26\na=rtpmap:26 JPEG/90000\n";
        assert!(matches!(parse_sdp(sdp), Err(Error::Unsupported)));
    }

    #[test]
    fn h264_single_nal_and_parameter_injection() {
        let sps = vec![0x67, 0x42, 0x00, 0x1f];
        let pps = vec![0x68, 0xce, 0x3c, 0x80];
        let params =
            ParameterSets { sps: Some(sps.clone()), pps: Some(pps.clone()), ..Default::default() };
        let mut d = H264Depacketizer::new(&params);
        let idr = vec![0x65, 0x88, 0x84];
        let packets = d.push(&parse_rtp(&rtp(1, 100, true, &idr)).unwrap());
        assert_eq!(packets.len(), 1);
        let Packet::Video { codec, keyframe, data } = &packets[0] else { panic!() };
        assert_eq!((*codec, *keyframe), (VideoCodec::H264, true));
        let expected: Vec<u8> = [annex_b(&sps), annex_b(&pps), annex_b(&idr)].concat();
        assert_eq!(data.as_ref(), expected.as_slice());
    }

    #[test]
    fn h264_stap_a_and_fu_a() {
        let params = ParameterSets::default();
        let mut d = H264Depacketizer::new(&params);
        let sps = [0x67, 1, 2];
        let pps = [0x68, 3];
        let idr = [0x65, 4, 5];
        let mut stap = vec![24];
        for nal in [&sps[..], &pps[..], &idr[..]] {
            stap.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            stap.extend_from_slice(nal);
        }
        let packets = d.push(&parse_rtp(&rtp(1, 50, true, &stap)).unwrap());
        assert_eq!(packets.len(), 1);
        assert!(matches!(&packets[0], Packet::Video { keyframe: true, .. }));

        // FU-A split into two packets.
        let mut d = H264Depacketizer::new(&ParameterSets::default());
        let start = [0x7c, 0x80 | 5, 0xaa, 0xbb];
        let end = [0x7c, 0x40 | 5, 0xcc];
        assert!(d.push(&parse_rtp(&rtp(1, 70, false, &start)).unwrap()).is_empty());
        let packets = d.push(&parse_rtp(&rtp(2, 70, true, &end)).unwrap());
        assert_eq!(packets.len(), 1);
        let Packet::Video { keyframe, data, .. } = &packets[0] else { panic!() };
        assert!(keyframe);
        assert_eq!(data.as_ref(), [0, 0, 0, 1, 0x65, 0xaa, 0xbb, 0xcc]);
    }

    #[test]
    fn h264_drops_after_sequence_gap_until_keyframe() {
        let mut d = H264Depacketizer::new(&ParameterSets::default());
        let p1 = rtp(1, 10, false, &[0x41, 1]);
        let p2 = rtp(3, 10, false, &[0x41, 2]);
        let p3 = rtp(4, 10, true, &[0x41, 3]);
        assert!(d.push(&parse_rtp(&p1).unwrap()).is_empty());
        assert!(d.push(&parse_rtp(&p2).unwrap()).is_empty());
        assert!(d.push(&parse_rtp(&p3).unwrap()).is_empty(), "corrupt frame dropped");
        let key = rtp(5, 20, true, &[0x65, 9]);
        let packets = d.push(&parse_rtp(&key).unwrap());
        assert_eq!(packets.len(), 1);
        assert!(matches!(&packets[0], Packet::Video { keyframe: true, .. }));
    }

    #[test]
    fn h265_single_ap_fu_and_params() {
        let params = ParameterSets::default();
        let mut d = H265Depacketizer::new(&params);
        // IDR_W_RADL: type 19 => first byte (19 << 1) = 0x26.
        let idr = [0x26, 0x01, 0x02];
        let packets = d.push(&parse_rtp(&rtp(1, 1, true, &idr)).unwrap());
        assert_eq!(packets.len(), 1);
        let Packet::Video { codec, keyframe, data } = &packets[0] else { panic!() };
        assert_eq!((*codec, *keyframe), (VideoCodec::H265, true));
        assert_eq!(data.as_ref(), [0, 0, 0, 1, 0x26, 0x01, 0x02]);

        // FU: type 19, start/end.
        let mut d = H265Depacketizer::new(&ParameterSets::default());
        let start = [49 << 1, 0x01, 0x80 | 19, 0xaa];
        let end = [49 << 1, 0x01, 0x40 | 19, 0xbb];
        assert!(d.push(&parse_rtp(&rtp(1, 2, false, &start)).unwrap()).is_empty());
        let packets = d.push(&parse_rtp(&rtp(2, 2, true, &end)).unwrap());
        assert_eq!(packets.len(), 1);
        let Packet::Video { keyframe, data, .. } = &packets[0] else { panic!() };
        assert!(keyframe);
        assert_eq!(data.as_ref(), [0, 0, 0, 1, 0x26, 0x01, 0xaa, 0xbb]);

        // AP with VPS, SPS, PPS and IDR.
        let mut d = H265Depacketizer::new(&ParameterSets::default());
        let nals: [Vec<u8>; 4] =
            [vec![32 << 1, 1], vec![33 << 1, 2], vec![34 << 1, 3], vec![19 << 1, 4]];
        let mut ap = vec![48 << 1, 1];
        for nal in &nals {
            ap.extend_from_slice(&(nal.len() as u16).to_be_bytes());
            ap.extend_from_slice(nal);
        }
        let packets = d.push(&parse_rtp(&rtp(1, 3, true, &ap)).unwrap());
        assert_eq!(packets.len(), 1);
        assert!(matches!(&packets[0], Packet::Video { keyframe: true, .. }));
        assert!(d.params.vps.is_some() && d.params.sps.is_some() && d.params.pps.is_some());
    }

    #[test]
    fn g711_audio_packets_pass_through() {
        let mut d = AudioDepacketizer { codec: AudioCodec::PcmAlaw, sample_rate: 8000 };
        let packet = d.push(&rtp(1, 1, false, &[0xd5, 0x55])).unwrap();
        let Packet::Audio { codec, sample_rate, data } = packet else { panic!() };
        assert_eq!(
            (codec, sample_rate, data.as_ref()),
            (AudioCodec::PcmAlaw, 8000, &[0xd5, 0x55][..])
        );
        assert!(d.push(&rtp(2, 2, false, &[])).is_none());
    }

    #[test]
    fn ignores_bad_rtp() {
        assert!(parse_rtp(&[0u8; 5]).is_none());
        let mut wrong_version = rtp(1, 1, false, &[0x65]);
        wrong_version[0] = 0x40;
        assert!(parse_rtp(&wrong_version).is_none());
        let mut bad_padding = rtp(1, 1, false, &[0x65]);
        bad_padding[0] |= 0x20;
        bad_padding.push(9);
        assert!(parse_rtp(&bad_padding).is_none());
    }
}
